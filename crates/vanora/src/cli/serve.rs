//! Server command and embedded IM bridge configuration for this executable.

use std::{
    env,
    ffi::OsString,
    fs,
    io::{self, IsTerminal},
    net::SocketAddr,
    path::PathBuf,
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
    runtime_prompt_templates, runtime_skill_catalog, user_config_dir, validate_session_name,
    workspace_resource_options,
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

    /// Override the client URL written to the daemon discovery file.
    #[arg(long, requires = "daemon_file", hide = true)]
    daemon_url: Option<String>,

    #[arg(long, requires = "tls_cert", hide = true)]
    lan_pairing: bool,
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

    let user_config_dir = user_config_dir()?;
    let (startup_settings, _) =
        load_workspace_settings(&args.runtime.tool_dir(), &user_config_dir)?;
    let mut store = startup_settings
        .session_store()
        .context("locate the session store")?;
    let mut startup_session_id = None;
    if let Some(selection) = args.runtime.session.as_deref() {
        let selection = resolve_session_selection(&store, selection)?;
        store = selection.store;
        startup_session_id = Some(selection.id);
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
    args.runtime.configure_action_review(&mut settings);
    let mut plugin_manager = PluginManager::empty();
    if !args.runtime.no_plugins {
        let plugin_config = PluginLoadConfig {
            workspace: &args.runtime.tool_dir(),
            user_config_dir: &user_config_dir,
            settings: &settings,
            cli_plugins: &args.runtime.plugins,
            workspace_trusted,
            trust_project: args.runtime.trust_project,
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
    refresh_model_catalog_for_run_config(&config).await;
    let resume_config =
        (explicit_model_selection || args.runtime.thinking.is_some()).then(|| config.clone());
    if config.thinking_selection == ThinkingSelection::Unspecified
        && let Some(selection) =
            settings.default_thinking_selection_for_model(config.provider.id(), &config.model)
    {
        config.thinking_selection = selection;
    }
    let durable_path = user_config_dir.join("durable.sqlite");
    let durable = crate::server::DurableManager::open_with_agent(&durable_path, &config, &settings);
    let durable = match durable {
        Ok(durable) => Some(durable),
        Err(error) => {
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
    let listener = tokio::net::TcpListener::bind(args.listen)
        .await
        .with_context(|| format!("bind Vanora server to {}", args.listen))?;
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
    let session_defaults = settings.session_defaults_for_model(config.provider.id(), &config.model);
    let resource_options = workspace_resource_options(&args.runtime, user_config_dir.clone());
    let sessions = crate::server::SessionManager::with_prompt_resources_at(
        store,
        user_config_dir.clone(),
        config,
        templates,
        skills,
    )
    .with_plugins(Arc::clone(&plugin_manager))
    .with_workspace_resource_options(resource_options)
    .with_session_defaults(session_defaults)
    .with_live_provider_auth();
    if let Some(id) = startup_session_id
        && !sessions.session_ids()?.contains(&id)
    {
        bail!("session {id} does not exist");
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

    let address = listener
        .local_addr()
        .context("read Vanora server listener address")?;
    let scheme = if tls.is_some() { "https" } else { "http" };
    eprintln!("Vanora server listening at {scheme}://{address}");
    eprintln!("session: {session_id}");
    if !generated_token {
        eprintln!("owner bearer token: read from VANORA_SERVER_TOKEN");
    } else if args.daemon_file.is_some() {
        eprintln!("owner bearer token: available in the daemon discovery file");
    } else if io::stderr().is_terminal() {
        eprintln!("owner bearer token (shown once): {owner_token}");
    } else {
        eprintln!("owner bearer token: set VANORA_SERVER_TOKEN for unattended clients");
    }

    // The endpoint is published only once the bound port and the owner token
    // are known, and the guard removes it again when this server exits.
    let _daemon_endpoint = args
        .daemon_file
        .as_deref()
        .map(|path| {
            DaemonEndpointFile::publish(
                path,
                daemon_url.unwrap_or_else(|| format!("{scheme}://{address}")),
                &owner_token,
            )
        })
        .transpose()?;

    // The bridge talks to this server like any client, with the owner token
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

    let grants_database = user_config_dir.join("grants.sqlite");
    let result = match (tls, durable, args.lan_pairing) {
        (Some(tls), durable, true) => {
            crate::server::serve_lan(
                listener,
                sessions,
                durable,
                owner_token,
                grants_database,
                tls,
            )
            .await
        }
        (Some(tls), Some(durable), false) => {
            crate::server::serve_tls(
                listener,
                sessions,
                durable,
                owner_token,
                grants_database,
                tls,
            )
            .await
        }
        (Some(tls), None, false) => {
            crate::server::serve_tls_without_durable(
                listener,
                sessions,
                owner_token,
                grants_database,
                tls,
            )
            .await
        }
        (None, Some(durable), false) => {
            crate::server::serve(listener, sessions, durable, owner_token, grants_database).await
        }
        (None, None, false) => {
            crate::server::serve_without_durable(listener, sessions, owner_token, grants_database)
                .await
        }
        (None, _, true) => bail!("LAN pairing requires TLS"),
    };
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

    #[test]
    fn serve_im_defaults_to_the_user_configuration() {
        let args = ServeArgs::try_parse_from(["vanora serve", "--im"]).expect("--im");
        assert_eq!(args.im, Some(PathBuf::from("~/.vanora/im.json")));
        let args =
            ServeArgs::try_parse_from(["vanora serve", "--im", "bridge.json"]).expect("--im FILE");
        assert_eq!(args.im, Some(PathBuf::from("bridge.json")));
        let args = ServeArgs::try_parse_from(["vanora serve"]).expect("no bridge");
        assert_eq!(args.im, None);
    }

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
