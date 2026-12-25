//! Server command and embedded IM bridge configuration for this executable.

use std::{
    env,
    ffi::OsString,
    fs,
    io::{self, IsTerminal},
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::runtime::{
    McpConfig, SessionId, ThinkingSelection,
    plugins::{PluginLoadConfig, PluginManager, load_plugins},
};
use anyhow::{Context, Result, bail};
use clap::Parser;

use crate::cli::{
    RunConfigMode, RuntimeArgs, apply_resumed_session_working_directory, build_run_config,
    daemon::DaemonEndpointFile, load_workspace_settings, refresh_model_catalog_for_run_config,
    remote_control, resolve_session_selection, restore_session_model_selection,
    runtime_prompt_templates, runtime_skill_catalog, store_opened_by_path, user_config_dir,
    validate_session_name, workspace_resource_options,
};

#[derive(Debug, Parser)]
#[command(
    name = "vanora serve",
    version,
    about = "Run the local Vanora HTTP/WebSocket server"
)]
struct ServeArgs {
    #[command(flatten)]
    runtime: RuntimeArgs,

    /// Set the session display name.
    #[arg(short = 'n', long = "name")]
    name: Option<String>,

    /// Numeric address for the server. Non-loopback addresses require --tls-cert and --tls-key.
    #[arg(long, default_value = "127.0.0.1:7717")]
    listen: SocketAddr,

    /// PEM certificate chain for HTTPS. Required with --tls-key and for remote listeners.
    #[arg(long, value_name = "PEM_FILE", requires = "tls_key")]
    tls_cert: Option<PathBuf>,

    /// PEM private key for HTTPS. Required with --tls-cert and for remote listeners.
    #[arg(long, value_name = "PEM_FILE", requires = "tls_cert")]
    tls_key: Option<PathBuf>,

    /// Also run the chat IM bridge in this process, connected to this server
    /// with its owner token. FILE defaults to ~/.vanora/im.json.
    #[arg(
        long,
        value_name = "FILE",
        num_args = 0..=1,
        default_missing_value = "~/.vanora/im.json"
    )]
    im: Option<PathBuf>,

    /// Publish this server's URL, owner token, and PID to FILE for
    /// `vanora daemon` and the TUI's `--daemon`. The file is removed on exit.
    #[arg(long, value_name = "FILE")]
    daemon_file: Option<PathBuf>,

    /// Override the connection URL written to the daemon discovery file.
    #[arg(long, requires = "daemon_file", hide = true)]
    daemon_url: Option<String>,

    #[arg(long, requires = "tls_cert", hide = true)]
    lan_pairing: bool,

    #[arg(long, requires = "lan_pairing", hide = true)]
    lan_listen: Vec<IpAddr>,
}

/// The pieces of a Core built from `vanora serve` options, before it serves.
struct PreparedCore {
    sessions: crate::server::SessionManager,
    durable: Option<crate::server::DurableManager>,
    plugin_manager: Arc<PluginManager>,
    user_config_dir: PathBuf,
    startup_session_id: Option<SessionId>,
    resume_config: Option<crate::runtime::RunConfig>,
}

/// A Core running inside this process for the terminal UI's `--no-daemon`
/// mode. It serves only on a loopback port with an owner token that never
/// leaves the process, so no other program can reach its sessions.
#[cfg(feature = "tui")]
pub(crate) struct EmbeddedCore {
    pub(crate) url: String,
    pub(crate) owner_token: String,
    pub(crate) stop: tokio::sync::oneshot::Sender<()>,
    pub(crate) stopped: tokio::task::JoinHandle<Result<()>>,
}

/// Start a Core inside this process from `vanora serve` options.
///
/// The terminal UI runs its conversations here when it does not share the
/// background Core. The options are the ones the shared Core would take, so
/// both modes build sessions the same way; only the listener, the owner
/// token, and the lifecycle differ.
#[cfg(feature = "tui")]
pub(crate) async fn start_embedded(argv: Vec<OsString>) -> Result<EmbeddedCore> {
    let mut args =
        ServeArgs::parse_from(std::iter::once(OsString::from("vanora serve")).chain(argv));
    // The terminal UI already applied its own agent directory. An embedded
    // Core must not reset an override that the UI set.
    if args.runtime.agent_dir.is_some() {
        crate::runtime::set_agent_dir_override(args.runtime.agent_dir.clone());
    }
    anyhow::ensure!(
        !args.runtime.no_session,
        "an embedded Core requires saved sessions"
    );
    // An embedded Core takes no paired devices or share grants, so it keeps
    // its Core state in a database of its own. The shared Core and other
    // terminals' embedded Cores each own theirs, so they all run side by
    // side over the same saved conversations.
    let state = super::headless_core::PrivateCoreState::create()?;
    let prepared = prepare(&mut args, true, Some(state.path())).await?;
    let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .context("bind the embedded Core to a loopback port")?;
    let address = listener
        .local_addr()
        .context("read the embedded Core address")?;
    let owner_token = SessionId::new().to_string();
    let (stop, stop_requested) = tokio::sync::oneshot::channel::<()>();
    let grants_database = crate::runtime::storage::state_path(state.path());
    let token = owner_token.clone();
    let stopped = tokio::spawn(async move {
        // The state directory lives as long as the Core that uses it.
        let _state = state;
        crate::server::serve_inner(
            listener,
            prepared.sessions,
            prepared.durable,
            token,
            grants_database,
            crate::server::ServeOptions {
                shutdown: Some(Box::pin(async move {
                    // A dropped sender stops the Core as well, so an
                    // embedding program that exits early never leaves it
                    // serving.
                    let _ = stop_requested.await;
                })),
                ..crate::server::ServeOptions::default()
            },
        )
        .await
    });
    Ok(EmbeddedCore {
        url: format!("http://{address}"),
        owner_token,
        stop,
        stopped,
    })
}

pub(crate) async fn run(argv: impl IntoIterator<Item = OsString>) -> Result<()> {
    let mut args = ServeArgs::parse_from(argv);
    crate::runtime::set_agent_dir_override(args.runtime.agent_dir.clone());
    validate_session_name(args.name.as_deref())?;
    if args.runtime.no_session {
        bail!("server mode requires a persistent session and cannot use --no-session");
    }
    if !args.listen.ip().is_loopback() && args.tls_cert.is_none() {
        bail!("non-loopback server listeners require --tls-cert and --tls-key");
    }
    let daemon_url = args
        .daemon_url
        .as_deref()
        .map(remote_control::advertised_url)
        .transpose()?;

    let (owner_token, generated_token) = match env::var("VANORA_SERVER_TOKEN") {
        Ok(token) => (token, false),
        Err(env::VarError::NotPresent) => (SessionId::new().to_string(), true),
        Err(error) => return Err(error).context("read VANORA_SERVER_TOKEN"),
    };
    crate::server::validate_owner_token(&owner_token)?;
    // Read the IM configuration before binding, so a mistake fails fast.
    let im_config = args
        .im
        .as_deref()
        .map(crate::im::ImConfig::load)
        .transpose()?;

    let tls = match (args.tls_cert.as_ref(), args.tls_key.as_ref()) {
        (Some(cert), Some(key)) => Some(crate::server::TlsConfig::from_pem_files(cert, key).await?),
        (None, None) => None,
        _ => bail!("--tls-cert and --tls-key must be provided together"),
    };

    let PreparedCore {
        sessions,
        durable,
        plugin_manager,
        user_config_dir,
        startup_session_id,
        resume_config,
    } = prepare(&mut args, false, None).await?;
    serve_prepared(
        args,
        ServeRun {
            sessions,
            durable,
            plugin_manager,
            user_config_dir,
            startup_session_id,
            resume_config,
            owner_token,
            generated_token,
            daemon_url,
            im_config,
            tls,
        },
    )
    .await
}

/// What `vanora serve` adds to a prepared Core before serving it.
struct ServeRun {
    sessions: crate::server::SessionManager,
    durable: Option<crate::server::DurableManager>,
    plugin_manager: Arc<PluginManager>,
    user_config_dir: PathBuf,
    startup_session_id: Option<SessionId>,
    resume_config: Option<crate::runtime::RunConfig>,
    owner_token: String,
    generated_token: bool,
    daemon_url: Option<String>,
    im_config: Option<crate::im::ImConfig>,
    tls: Option<crate::server::TlsConfig>,
}

/// Build the session manager and its resources from `vanora serve` options.
/// Builds a conversation from the options a terminal would have started a Core
/// of its own with, the way [`prepare`] builds a Core's startup configuration
/// from them. The conversation's workspace replaces their `--tool-dir`, and an
/// `--agent-dir` among them is ignored: a terminal with another agent
/// directory reaches the shared Core of that directory.
fn session_launcher() -> crate::server::SessionLauncher {
    Arc::new(|launch: Vec<String>, workspace: PathBuf| {
        Box::pin(async move {
            let mut args =
                ServeArgs::try_parse_from(std::iter::once("vanora serve".to_owned()).chain(launch))
                    .map_err(|error| anyhow::anyhow!("invalid launch options: {error}"))?;
            args.runtime.tool_dir = Some(workspace);
            let user_config_dir = user_config_dir()?;
            let (mut settings, workspace_trusted) =
                load_workspace_settings(&args.runtime.tool_dir(), &user_config_dir)?;
            args.runtime.configure_action_review(&mut settings);
            let mut config = build_run_config(
                &args.runtime,
                &settings,
                &user_config_dir,
                workspace_trusted,
                RunConfigMode::CoreHost,
            )
            .await?;
            if config.thinking_selection == ThinkingSelection::Unspecified
                && let Some(selection) = settings
                    .default_thinking_selection_for_model(config.provider.id(), &config.model)
            {
                config.thinking_selection = selection;
            }
            Ok(crate::server::SessionLaunch {
                config,
                resource_options: workspace_resource_options(&args.runtime, user_config_dir),
            })
        })
    })
}

/// `state_directory` holds the Core's own state database (owner requests,
/// grants); `None` keeps it with the user's configuration.
async fn prepare(
    args: &mut ServeArgs,
    refresh_catalog_in_background: bool,
    state_directory: Option<&Path>,
) -> Result<PreparedCore> {
    let user_config_dir = user_config_dir()?;
    let (startup_settings, _) =
        load_workspace_settings(&args.runtime.tool_dir(), &user_config_dir)?;
    let mut store = startup_settings
        .session_store()
        .context("locate the session store")?;
    let configured_store = store.clone();
    let mut startup_session_id = None;
    let mut opened_by_path = false;
    if let Some(selection) = args.runtime.session.as_deref() {
        let selection = resolve_session_selection(&store, selection)?;
        store = selection.store;
        startup_session_id = Some(selection.id);
        opened_by_path = selection.opened_by_path;
    }
    let explicit_model_selection = args.runtime.provider.is_some()
        || args.runtime.model.is_some()
        || args.runtime.api.is_some()
        || env::var_os("VANORA_PROVIDER").is_some();
    if let Some(id) = startup_session_id {
        apply_resumed_session_working_directory(&mut args.runtime, &store, id)?;
        if !explicit_model_selection {
            restore_session_model_selection(&mut args.runtime, &store, id)?;
        }
    }
    fs::create_dir_all(&user_config_dir)
        .with_context(|| format!("create Vanora data directory {}", user_config_dir.display()))?;
    let (mut settings, workspace_trusted) =
        load_workspace_settings(&args.runtime.tool_dir(), &user_config_dir)?;
    if opened_by_path {
        store = store_opened_by_path(store, Some(configured_store), &settings)?;
    }
    args.runtime.configure_action_review(&mut settings);
    let mut plugin_manager = PluginManager::empty();
    if !args.runtime.no_plugins {
        let plugin_config = PluginLoadConfig {
            workspace: &args.runtime.tool_dir(),
            user_config_dir: &user_config_dir,
            settings: &settings,
            cli_plugins: &args.runtime.plugins,
            workspace_trusted,
            // A Core loads plugins for every client, so the user's choice to
            // always trust project plugins applies here as it did in the
            // terminal UI before conversations ran in a Core.
            trust_project: args.runtime.trust_project || settings.trust_project_plugins,
        };
        for error in load_plugins(&mut plugin_manager, &plugin_config).await {
            eprintln!("vanora: plugin: {error}");
        }
    }
    let plugin_manager = Arc::new(plugin_manager);
    crate::runtime::plugins::set_global_plugins(Arc::clone(&plugin_manager));
    let mut config = build_run_config(
        &args.runtime,
        &settings,
        &user_config_dir,
        workspace_trusted,
        RunConfigMode::CoreHost,
    )
    .await?;
    for (plugin, path) in plugin_manager.mcp_paths() {
        match McpConfig::load_from_path(&path) {
            Ok(plugin_mcp) => {
                for (name, server) in plugin_mcp.servers {
                    config
                        .mcp
                        .servers
                        .insert(format!("{plugin}__{name}"), server);
                }
            }
            Err(error) => eprintln!(
                "vanora: plugin {plugin} MCP config {}: {error:#}",
                path.display()
            ),
        }
    }
    if refresh_catalog_in_background {
        // The terminal UI opens before the catalog arrives; a session reads
        // the refreshed catalog the next time it lists models.
        let catalog_config = config.clone();
        tokio::spawn(async move { refresh_model_catalog_for_run_config(&catalog_config).await });
    } else {
        refresh_model_catalog_for_run_config(&config).await;
    }
    let resume_config =
        (explicit_model_selection || args.runtime.thinking.is_some()).then(|| config.clone());
    if config.thinking_selection == ThinkingSelection::Unspecified
        && let Some(selection) =
            settings.default_thinking_selection_for_model(config.provider.id(), &config.model)
    {
        config.thinking_selection = selection;
    }
    let durable_path = user_config_dir.join("durable.sqlite");
    // Durable tasks belong to the shared Core, whose store takes an owner
    // lock and whose scheduler runs them. A private Core (one with a state
    // directory of its own) leaves both alone, as a terminal that ran its
    // conversations itself always did, so it neither keeps the shared Core
    // from its Durable routes nor warns about the lock it cannot take.
    let durable = if state_directory.is_some() {
        None
    } else {
        Some(crate::server::DurableManager::open_with_agent(
            &durable_path,
            &config,
            &settings,
        ))
    };
    let durable = match durable {
        None => None,
        Some(Ok(durable)) => Some(durable),
        Some(Err(error)) => {
            eprintln!(
                "vanora: warning: could not open the optional Durable task store at {}: {error:#}",
                durable_path.display()
            );
            eprintln!(
                "vanora: continuing without Durable routes and the Durable scheduler; sessions remain available"
            );
            None
        }
    };
    let templates = runtime_prompt_templates(
        &args.runtime,
        &settings,
        Some(&config.agent_user_dir),
        Some(plugin_manager.as_ref()),
        workspace_trusted,
    );
    let skills = runtime_skill_catalog(
        &args.runtime,
        &settings,
        Some(&config.agent_user_dir),
        Some(plugin_manager.as_ref()),
        workspace_trusted,
    );
    let mut session_defaults =
        settings.session_defaults_for_model(config.provider.id(), &config.model);
    if args.runtime.ultracode {
        session_defaults.ultracode_enabled = true;
    }
    let mut resource_options = workspace_resource_options(&args.runtime, user_config_dir.clone());
    resource_options.host_plugins = Some(Arc::clone(&plugin_manager));
    let mut sessions = crate::server::SessionManager::with_prompt_resources_at(
        store,
        state_directory.map_or_else(|| user_config_dir.clone(), Path::to_path_buf),
        config,
        templates,
        skills,
    )
    .with_plugins(Arc::clone(&plugin_manager))
    .with_workspace_resource_options(resource_options)
    .with_session_defaults(session_defaults)
    .with_live_provider_auth()
    .with_live_startup_resources()
    .with_session_launcher(session_launcher());
    if !explicit_model_selection {
        sessions = sessions.with_live_default_model();
    }
    if let Some(id) = startup_session_id
        && !sessions.session_ids()?.contains(&id)
    {
        bail!("session {id} does not exist");
    }
    Ok(PreparedCore {
        sessions,
        durable,
        plugin_manager,
        user_config_dir,
        startup_session_id,
        resume_config,
    })
}

/// Bind, publish, and serve a prepared Core with its startup session.
async fn serve_prepared(args: ServeArgs, run: ServeRun) -> Result<()> {
    let ServeRun {
        sessions,
        durable,
        plugin_manager,
        user_config_dir,
        startup_session_id,
        resume_config,
        owner_token,
        generated_token,
        daemon_url,
        im_config,
        tls,
    } = run;
    let listener = tokio::net::TcpListener::bind(args.listen)
        .await
        .with_context(|| format!("bind Vanora server to {}", args.listen))?;
    let address = listener
        .local_addr()
        .context("read Vanora server listener address")?;
    let mut lan_listeners = Vec::new();
    for ip in args.lan_listen {
        anyhow::ensure!(
            crate::protocol::lan::is_lan_ip(ip) && crate::protocol::lan::is_lan_ip(address.ip()),
            "additional LAN listeners require private addresses"
        );
        let extra = SocketAddr::new(ip, address.port());
        match tokio::net::TcpListener::bind(extra).await {
            Ok(listener) => lan_listeners.push(listener),
            Err(error) => eprintln!("vanora: skipping unavailable LAN address {extra}: {error}"),
        }
    }
    let session = if let Some(id) = startup_session_id {
        let restored = match resume_config {
            Some(config) => sessions.resume_session_with_config(id, config).await,
            None => sessions.resume_session(id).await,
        };
        match restored {
            Ok(session) => Some(session),
            Err(error) => {
                eprintln!("vanora: could not restore session {id} at startup: {error:#}");
                eprintln!(
                    "vanora: starting without its worker; reconnect to session {id} to retry"
                );
                None
            }
        }
    } else {
        Some(sessions.create_session()?)
    };
    if let Some(name) = args.name.as_deref() {
        match &session {
            Some(session) => session.set_session_name(name).await?,
            None => eprintln!(
                "vanora: session name {name:?} was not applied because the startup session is not restored"
            ),
        }
    }
    let session_id = match session.as_ref() {
        Some(session) => session.session_id(),
        None => startup_session_id.context("server startup has no session ID")?,
    };

    let scheme = if tls.is_some() { "https" } else { "http" };
    eprintln!("Vanora server listening at {scheme}://{address}");
    let additional_lan_addresses = lan_listeners
        .iter()
        .map(tokio::net::TcpListener::local_addr)
        .collect::<io::Result<Vec<_>>>()?;
    for extra in &additional_lan_addresses {
        eprintln!("Vanora server listening at {scheme}://{extra}");
    }
    eprintln!("session: {session_id}");
    if !generated_token {
        eprintln!("owner bearer token: read from VANORA_SERVER_TOKEN");
    } else if args.daemon_file.is_some() {
        eprintln!("owner bearer token: available in the daemon discovery file");
    } else if io::stderr().is_terminal() {
        eprintln!("owner bearer token (shown once): {owner_token}");
    } else {
        eprintln!("owner bearer token: set VANORA_SERVER_TOKEN for unattended peers");
    }

    // `vanora daemon stop` can follow as soon as the endpoint is published, so
    // this server listens for it before that.
    let shutdown = match &args.daemon_file {
        Some(_) => Some(crate::server::process_shutdown_trigger()?),
        None => None,
    };

    // The endpoint is published only once the bound port and the owner token
    // are known, and the guard removes it again when this server exits.
    let mut daemon_endpoint = args
        .daemon_file
        .as_deref()
        .map(|path| {
            DaemonEndpointFile::publish(
                path,
                daemon_url.unwrap_or_else(|| format!("{scheme}://{address}")),
                &owner_token,
                additional_lan_addresses,
            )
        })
        .transpose()?;

    // The bridge talks to this server like any peer, with the owner token
    // held in memory. Its adapters start now; it contacts the server only
    // when chat messages arrive, after `serve` accepts connections below.
    let im_bridge = match im_config {
        Some(im_config) => {
            let server = embedded_im_server(&im_config, address, tls.is_some(), &owner_token)?;
            Some(
                Box::pin(crate::im::start_with_plugins(
                    im_config,
                    Some(server),
                    Some(plugin_manager.clone()),
                ))
                .await
                .context("start the IM bridge")?,
            )
        }
        None => None,
    };

    let schedule = if args.runtime.no_plugins {
        None
    } else {
        Some(
            plugin_manager
                .start_scheduler(&user_config_dir)
                .await
                .context("start durable plugin scheduler")?,
        )
    };
    let grants_database = crate::runtime::storage::state_path(&user_config_dir);
    let result = crate::server::serve_inner(
        listener,
        sessions,
        durable,
        owner_token,
        grants_database,
        crate::server::ServeOptions {
            manage_im: args.daemon_file.is_some() && args.im.is_none(),
            tls,
            lan_pairing: args.lan_pairing,
            lan_listeners,
            local_endpoints: daemon_endpoint
                .as_mut()
                .and_then(DaemonEndpointFile::take_local_endpoints),
            shutdown,
        },
    )
    .await;
    if let Some(schedule) = schedule {
        schedule.stop().await?;
    }
    if let Some(im_bridge) = im_bridge {
        im_bridge.stop().await;
    }
    result
}

/// The server endpoint `vanora serve --im` hands its own bridge.
///
/// A plain loopback listener is reached directly. Behind TLS the certificate
/// names a host, so the IM configuration must give `server.url` with it.
fn embedded_im_server(
    im_config: &crate::im::ImConfig,
    address: SocketAddr,
    tls: bool,
    owner_token: &str,
) -> Result<crate::im::ServerConfig> {
    let url = match &im_config.server {
        Some(server) => server.url.clone(),
        None if !tls => format!("http://{address}"),
        None => bail!(
            "`vanora serve --im` with TLS needs `server.url` in the IM configuration, \
             an https URL whose host matches the certificate"
        ),
    };
    let server = crate::im::ServerConfig {
        url,
        token: Some(owner_token.to_owned()),
        token_env: None,
    };
    server.validate_url()?;
    Ok(server)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn im_config(value: serde_json::Value) -> crate::im::ImConfig {
        serde_json::from_value(value).expect("IM configuration")
    }

    #[test]
    fn the_embedded_bridge_reaches_its_own_server_with_the_owner_token() {
        let address: SocketAddr = "127.0.0.1:7717".parse().expect("address");
        let config = im_config(serde_json::json!({
            "owners": ["tg:1"],
            "channels": [{ "name": "tg", "adapter": "telegram" }]
        }));
        let server = embedded_im_server(&config, address, false, "owner-token").expect("loopback");
        assert_eq!(server.url, "http://127.0.0.1:7717");
        assert_eq!(server.token.as_deref(), Some("owner-token"));
        assert_eq!(server.token_env, None);

        let error =
            embedded_im_server(&config, address, true, "owner-token").expect_err("TLS needs a URL");
        assert!(error.to_string().contains("server.url"), "{error:#}");

        let config = im_config(serde_json::json!({
            "server": { "url": "https://vanora.example:7717", "tokenEnv": "UNUSED" },
            "owners": ["tg:1"],
            "channels": [{ "name": "tg", "adapter": "telegram" }]
        }));
        let server = embedded_im_server(&config, address, true, "owner-token").expect("TLS");
        assert_eq!(server.url, "https://vanora.example:7717");
        assert_eq!(server.token.as_deref(), Some("owner-token"));
    }
}
