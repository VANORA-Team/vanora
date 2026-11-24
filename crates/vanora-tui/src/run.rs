use super::*;
use crate::slash_commands::{CommandAccess, CommandContext, PromptSubmission, SubmissionOutcome};

/// The most worker events one loop iteration applies before it reads terminal input
/// again. Codex applies one event per select; a bounded batch keeps the per-iteration
/// poll work amortized while a burst still cannot hold a key back for longer than the
/// batch takes to apply.
pub(crate) const WORKER_EVENT_BATCH: usize = 64;

/// Applies up to [`WORKER_EVENT_BATCH`] queued worker events, oldest first, and reports
/// whether more are still waiting.
pub(crate) fn drain_worker_events(
    deferred: &mut VecDeque<(usize, UiEvent)>,
    event_rx: &mut mpsc::UnboundedReceiver<(usize, UiEvent)>,
    mut apply: impl FnMut(usize, UiEvent),
) -> bool {
    let mut applied = 0;
    while applied < WORKER_EVENT_BATCH {
        let Some((tab_id, event)) = deferred.pop_front().or_else(|| event_rx.try_recv().ok())
        else {
            return false;
        };
        apply(tab_id, event);
        applied += 1;
    }
    !deferred.is_empty() || !event_rx.is_empty()
}

/// Hands a prompt to the session. A local session takes it on the same ordered channel as
/// the settings, so a setting submitted earlier is applied before the prompt starts a turn;
/// a remote tab sends it on its own channel, which is already ordered by request id.
pub(crate) fn send_prompt(tab: &Tab, remote: bool, prompt: TuiPrompt) -> bool {
    if remote {
        return tab
            .prompt_tx
            .as_ref()
            .is_some_and(|tx| tx.send(prompt).is_ok());
    }
    tab.setting_tx
        .send(SessionSettingRequest::Prompt(prompt))
        .is_ok()
}

/// Appends the prompt a user submitted to the transcript.
///
/// A `/skill:<name>` command becomes a collapsible skill card showing the name and its arguments;
/// every other prompt stays a normal user message. The session still receives `prompt` unchanged.
pub(crate) fn append_submitted_prompt(transcript: &mut Transcript, prompt: &str, attached: &str) {
    if let Some((name, arguments)) = skill_command_parts(prompt) {
        append_skill_card(transcript, EntryId::new(), name, arguments);
    } else {
        append_user_transcript_message(transcript, &sanitize_terminal_text(prompt), attached);
    }
}

/// Splits pi's `/skill:<name> <arguments>` prompt form into the skill name and its arguments.
///
/// An empty name is not a skill command, so its prompt stays a user message.
fn skill_command_parts(prompt: &str) -> Option<(&str, &str)> {
    let rest = prompt.strip_prefix("/skill:")?;
    let (name, arguments) = rest.split_once(' ').unwrap_or((rest, ""));
    (!name.is_empty()).then_some((name, arguments.trim()))
}

/// Persist one HTTP idle timeout choice and apply it to new HTTP clients.
///
/// A failed save reports the error and leaves the settings row value unchanged.
pub(crate) fn set_http_idle_timeout(app: &mut App, settings_path: &Path, timeout_ms: u64) {
    match vanora_core::persist_http_idle_timeout_at(settings_path, Some(timeout_ms)) {
        Ok(()) => {
            vanora_core::configure_http_idle_timeout(timeout_ms);
            app.http_idle_timeout_ms = timeout_ms;
            app.status = format!(
                "HTTP idle timeout: {}",
                format_http_idle_timeout(timeout_ms)
            );
        }
        Err(error) => {
            app.status = format!(
                "HTTP idle timeout: could not save: {}",
                sanitize_terminal_text(&format!("{error:#}"))
            );
        }
    }
}

/// Persist one transport choice and apply it to the local session.
///
/// A failed save reports the error and leaves the settings row value unchanged.
/// Remote tabs persist the choice without applying it to their server-side
/// session, so the row keeps showing the transport the remote session uses.
pub(crate) fn set_preferred_transport(
    app: &mut App,
    settings_path: &Path,
    setting_tx: &mpsc::UnboundedSender<SessionSettingRequest>,
    transport: PreferredTransport,
    local_session: bool,
) {
    match vanora_core::persist_preferred_transport_at(settings_path, Some(transport)) {
        Ok(()) if local_session => {
            app.preferred_transport = transport;
            let _ = setting_tx.send(SessionSettingRequest::Transport(transport));
            app.status = format!("Transport: {}", transport.as_str());
        }
        Ok(()) => {
            app.status = format!(
                "Transport: {} saved · remote session keeps its server transport",
                transport.as_str()
            );
        }
        Err(error) => {
            app.status = format!(
                "Transport: could not save: {}",
                sanitize_terminal_text(&format!("{error:#}"))
            );
        }
    }
}

/// Persist one install telemetry choice and apply it to the local session.
///
/// A failed save reports the error and leaves the settings row value unchanged.
/// Remote tabs persist the choice without applying it to their server-side
/// session, so the row keeps showing what the remote session sends.
pub(crate) fn set_install_telemetry(
    app: &mut App,
    settings_path: &Path,
    setting_tx: &mpsc::UnboundedSender<SessionSettingRequest>,
    enabled: bool,
    local_session: bool,
) {
    match vanora_core::persist_install_telemetry_at(settings_path, Some(enabled)) {
        Ok(()) if local_session => {
            app.install_telemetry = enabled;
            let _ = setting_tx.send(SessionSettingRequest::InstallTelemetry(enabled));
            app.status = format!("Install telemetry: {}", bool_value(enabled));
        }
        Ok(()) => {
            app.status = format!(
                "Install telemetry: {} saved · remote session keeps its server telemetry",
                bool_value(enabled)
            );
        }
        Err(error) => {
            app.status = format!(
                "Install telemetry: could not save: {}",
                sanitize_terminal_text(&format!("{error:#}"))
            );
        }
    }
}

/// Steps the open search when a left press lands on one of the search box's navigation buttons,
/// and reports whether the press was a button's, so the transcript press starts no selection.
///
/// The frame that painted the box reported the cells, so a press that lands there steps the same
/// way the search's own keys do; a box the last frame painted and that has since closed leaves the
/// press to whatever replaced it.
pub(crate) fn search_button_press(
    app: &mut App,
    hits: &SearchButtonHits,
    mouse: MouseEvent,
) -> bool {
    let Some(button) = hits.at(mouse) else {
        return false;
    };
    if app.search.is_none() {
        return false;
    }
    step_transcript_search(app, button == SearchButton::Next);
    true
}

/// Rewrites `--daemon` into the remote path it stands for: the daemon's URL and
/// owner token as `--server` and `--server-token`, with a new session unless the
/// user chose one.
fn attach_to_daemon(args: &mut Args) -> Result<()> {
    if args.server.is_some() || args.server_token.is_some() {
        bail!("--daemon cannot be combined with --server or --server-token");
    }
    if args.provider.is_some()
        || args.model.is_some()
        || args.base_url.is_some()
        || args.google_cloud_project.is_some()
        || args.google_cloud_location.is_some()
        || args.api.is_some()
        || args.thinking.is_some()
        || args.api_key.is_some()
        || args.resume.is_some()
    {
        bail!("local provider and --resume options cannot be combined with --daemon");
    }
    let endpoint = resolve_daemon_endpoint()?;
    args.server = Some(endpoint.url);
    args.server_token = Some(endpoint.token);
    if args.session.is_none() {
        args.new_session = true;
    }
    Ok(())
}

/// Reads the daemon's published endpoint, starting the daemon when the
/// discovery file is missing or names a process that is gone.
fn resolve_daemon_endpoint() -> Result<vanora_core::daemon::DaemonEndpoint> {
    let path = vanora_core::daemon::daemon_file_path()?;
    if let Ok(Some(endpoint)) = vanora_core::daemon::read_daemon_endpoint(&path)
        && vanora_core::daemon::endpoint_is_live(endpoint.pid)
    {
        return Ok(endpoint);
    }
    // `vanora daemon start` waits for the endpoint and reports its own log on
    // failure, so this needs no second wait loop.
    let executable = env::current_exe().context("locate the vanora executable")?;
    let output = std::process::Command::new(executable)
        .arg("daemon")
        .arg("start")
        .output()
        .context("start the Vanora daemon")?;
    if !output.status.success() {
        bail!(
            "could not start the Vanora daemon: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    vanora_core::daemon::read_daemon_endpoint(&path)?
        .filter(|endpoint| vanora_core::daemon::endpoint_is_live(endpoint.pid))
        .context("the Vanora daemon did not publish its endpoint")
}

pub async fn run(start_lan_host: hosts::StartLanHost) -> Result<()> {
    run_with_args(Args::parse(), start_lan_host).await
}

/// Resume a session chosen in the local history browser.
pub async fn resume_local_session(
    id: SessionId,
    tool_dir: PathBuf,
    start_lan_host: hosts::StartLanHost,
) -> Result<()> {
    let mut args = Args::try_parse_from(["vanora"])?;
    args.resume = Some(id);
    args.tool_dir = Some(tool_dir);
    run_with_args(args, start_lan_host).await
}

async fn run_with_args(mut args: Args, start_lan_host: hosts::StartLanHost) -> Result<()> {
    if args.daemon {
        attach_to_daemon(&mut args)?;
    }
    theme::initialize_for_terminal(args.use_theme.as_deref())?;
    preferences::initialize(theme::settings_path());
    // The first markdown render asks whether links can be hyperlinks, which inside tmux waits up
    // to a second for `tmux display-message`, and the first mermaid fence needs the diagram
    // engine's bundle evaluated. Both start now, off the thread that paints frames.
    let _ = std::thread::Builder::new()
        .name("vanora-hyperlink-probe".to_owned())
        .spawn(|| {
            let _ = terminal_supports_hyperlinks();
        });
    if preferences::markdown_mermaid() != preferences::MarkdownMermaidMode::Off {
        widgets::markdown::warm_mermaid_renderer();
    }
    // `tuiMode` is read once: switching it repaints the whole screen model, so the
    // settings picker only persists the value and asks for a restart.
    let tui_mode = preferences::current().tui_mode;
    let prompt = args.prompt.join(" ");
    let keybindings_path = args.keybindings.clone().or_else(|| {
        user_config_dir()
            .ok()
            .map(|directory| directory.join("keybindings.json"))
    });
    let keymap = keymap::KeymapCell::new(keybindings_path);
    for warning in keymap.current().diagnostics() {
        eprintln!("vanora-tui: warning: {warning}");
    }
    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<(usize, UiEvent)>();
    let host_profiles = match hosts::load_profiles() {
        Ok(profiles) => profiles,
        Err(error) if args.host.is_some() => return Err(error),
        Err(error) => {
            eprintln!("vanora-tui: could not load host profiles · {error:#}");
            hosts::HostProfiles::default()
        }
    };
    let explicit_project_trust = args.trust_project;
    let interactive = io::stdout().is_terminal() && io::stdin().is_terminal();
    let (mode, initial_tab, resumed_transcript, resumed_prompts) = if args.server.is_some()
        || args.host.is_some()
    {
        if args.provider.is_some()
            || args.model.is_some()
            || args.base_url.is_some()
            || args.google_cloud_project.is_some()
            || args.google_cloud_location.is_some()
            || args.api.is_some()
            || args.thinking.is_some()
            || args.api_key.is_some()
            || args.resume.is_some()
        {
            bail!("local provider and --resume options cannot be combined with --server or --host");
        }
        let client = if let Some(name) = args.host.as_deref() {
            host_profiles
                .get(name)
                .with_context(|| format!("unknown host {name:?} in the host profiles"))?
                .client(name)?
        } else {
            let token = args
                .server_token
                .clone()
                .or_else(|| env::var("VANORA_SERVER_TOKEN").ok())
                .context("provide --server-token or set VANORA_SERVER_TOKEN")?;
            RemoteServerClient::new(
                args.server
                    .as_deref()
                    .context("missing remote server URL")?,
                token,
            )?
        };
        let remote =
            RemoteSessionMode::connect(client, args.host.as_deref().map(Arc::from), keymap).await?;
        if remote.access.is_view_only() && !prompt.trim().is_empty() {
            bail!("view-only session grants cannot submit a startup prompt");
        }
        let session_id = choose_remote_session(
            &remote.client,
            &remote.access,
            args.session.as_deref(),
            args.new_session,
        )
        .await?;
        let tab = remote.open_tab(1, &session_id, event_tx.clone()).await?;
        (SessionMode::Remote(Box::new(remote)), tab, None, Vec::new())
    } else {
        if args.server_token.is_some() || args.session.is_some() || args.new_session {
            bail!("--server-token, --session, and --new-session require --server or --host");
        }
        let explicit_tool_dir = args.tool_dir_is_explicit();
        let mut tool_dir = args.tool_dir();
        let user_config_dir = user_config_dir()?;
        let mut vanora_settings = VanoraSettings::load(&tool_dir, &user_config_dir);
        let store = vanora_settings
            .session_store()
            .context("locate the session store")?;
        let mut resumed_snapshot = None;
        if let Some(id) = args.resume {
            // One read serves the working directory, the model selection, and the transcript the
            // tab starts from, instead of parsing the same session three times.
            let snapshot = store
                .load(id)
                .with_context(|| format!("load session {id}"))?;
            if !explicit_tool_dir
                && let Some(cwd) = vanora_core::session_working_directory(&snapshot)
            {
                tool_dir = cwd;
                args.tool_dir = Some(tool_dir.clone());
                vanora_settings = VanoraSettings::load(&tool_dir, &user_config_dir);
            }
            restore_session_model_selection(&mut args, &snapshot)?;
            resumed_snapshot = Some((id, snapshot));
        }
        // Resolve project plugin trust before any tab loads plugins. This runs
        // while the terminal is still on the normal screen, so an Ask prompt
        // can use plain stdout and temporary raw mode.
        match project_trust_decision(
            preferences::current().default_project_trust,
            interactive,
            args.trust_project,
            args.no_plugins,
        ) {
            ProjectTrustDecision::Trust => args.trust_project = true,
            ProjectTrustDecision::Skip => {}
            ProjectTrustDecision::Prompt => {
                match trust_prompt::untrusted_project_plugins(
                    &tool_dir,
                    &vanora_settings.trusted_plugins,
                ) {
                    Ok(entries) if entries.is_empty() => {}
                    Ok(entries) => match trust_prompt::prompt(&entries) {
                        Ok(trust_prompt::TrustPromptChoice::Trust) => {
                            if let Err(error) = preferences::merge_trusted_plugins(
                                theme::settings_path().as_path(),
                                &entries,
                            ) {
                                eprintln!(
                                    "vanora-tui: could not save project plugin trust: {error:#}"
                                );
                            }
                            args.trust_project = true;
                        }
                        Ok(trust_prompt::TrustPromptChoice::Skip) => {}
                        Err(error) => {
                            eprintln!("vanora-tui: project plugin trust prompt: {error}");
                        }
                    },
                    Err(error) => {
                        eprintln!("vanora-tui: could not hash project plugins: {error:#}");
                    }
                }
            }
        }
        // The saved default only applies to the automatic selection; an explicit --provider,
        // --model, VANORA_PROVIDER, or a resumed session's model wins over it.
        let configured_default_model = if args.provider.is_none()
            && args.model.is_none()
            && env::var_os("VANORA_PROVIDER").is_none()
        {
            vanora_settings.default_model.clone()
        } else {
            None
        };
        let provider_name = args
            .provider
            .clone()
            .or_else(|| env::var("VANORA_PROVIDER").ok());
        let model_config = ModelConfig::load_default_shared()?;
        let requested_provider = provider_name
            .as_deref()
            .map(|provider| {
                model_config.provider_kind(provider)?.with_context(|| {
                    format!(
                        "unknown Vanora provider {provider:?}; define it in ~/.vanora/models.json"
                    )
                })
            })
            .transpose()?;
        let requested_provider_for_scope = requested_provider.clone();
        if requested_provider.is_none()
            && (args.model.is_some()
                || args.api_key.is_some()
                || args.base_url.is_some()
                || args.google_cloud_project.is_some()
                || args.google_cloud_location.is_some())
        {
            bail!(
                "--model, --api-key, and provider-specific endpoint options require --provider or VANORA_PROVIDER"
            );
        }
        let mut signed_out = false;
        let (provider, model, auth, autocomplete_models) = if let Some(model) = args.model.as_ref()
        {
            let provider = requested_provider
                .context("select a provider with --provider or VANORA_PROVIDER")?;
            validate_provider_api(&provider, args.api)?;
            let auth = vanora_core::resolve_provider_auth(
                provider.clone(),
                args.api_key.clone(),
                args.base_url.as_deref(),
                true,
            )
            .await?;
            let auth = vanora_core::apply_configured_model_auth(&provider, model, auth).await?;
            let mut autocomplete_models = model_config.chat_models(provider.id())?;
            if let Some(api) = args.api {
                autocomplete_models.retain(|candidate| candidate.api == api.as_str());
            }
            (provider, model.clone(), auth, autocomplete_models)
        } else {
            let candidates = vanora_core::configured_chat_models_with_config(
                requested_provider.clone(),
                args.api,
                args.api_key.clone(),
                args.base_url.as_deref(),
                Some(model_config.as_ref()),
            )
            .await?;
            let autocomplete_models = candidates
                .iter()
                .flat_map(|provider| provider.models.iter().cloned())
                .collect::<Vec<_>>();
            let selected =
                select_configured_default_model(&candidates, configured_default_model.as_deref())
                    .or_else(|| vanora_core::select_configured_chat_model(&candidates));
            match selected {
                Some((selected_provider, selected_model)) => {
                    let auth = vanora_core::apply_configured_model_auth(
                        &selected_provider.provider,
                        &selected_model.id,
                        selected_provider.auth.clone(),
                    )
                    .await?;
                    if args.api.is_some() {
                        validate_provider_api(&selected_provider.provider, args.api)?;
                    }
                    (
                        selected_provider.provider.clone(),
                        selected_model.id.clone(),
                        auth,
                        autocomplete_models,
                    )
                }
                // An explicit provider or API is a selection the user made, so finding nothing for
                // it stays an error instead of a session on some other provider.
                None if requested_provider.is_some() || args.api.is_some() => {
                    match &requested_provider {
                        Some(requested_provider) => bail!(
                            "no authenticated chat model is available for provider {}; pass --model to select one explicitly",
                            requested_provider.id()
                        ),
                        None => bail!(
                            "no authenticated provider chat model uses the requested API; configure provider auth or pass --provider and --model"
                        ),
                    }
                }
                // Nothing is signed in yet: open the TUI anyway so `/login` can fix that.
                None => {
                    signed_out = true;
                    let (provider, model) = signed_out_placeholder_model()?;
                    (
                        provider,
                        model,
                        vanora_core::ResolvedProviderAuth::default(),
                        autocomplete_models,
                    )
                }
            }
        };
        let model_record = autocomplete_models
            .iter()
            .find(|record| record.provider == provider.id() && record.id == model)
            .cloned()
            .or_else(|| vanora_core::model_catalog::find_model(provider.id(), &model));
        let thinking_autocomplete_items = model_record.as_ref().map_or_else(
            || prompt_model_thinking_items(false, None),
            |record| {
                prompt_model_thinking_items(
                    record.capabilities.reasoning,
                    record.thinking_level_map.as_ref(),
                )
            },
        );
        let mut model_autocomplete_items = autocomplete_models
            .iter()
            .map(|record| {
                prompt_model_autocomplete_item(&record.provider, &record.id, Some(&record.name))
            })
            .collect::<Vec<_>>();
        let current_model_item = prompt_model_autocomplete_item(
            provider.id(),
            &model,
            model_record.as_ref().map(|record| record.name.as_str()),
        );
        if !model_autocomplete_items
            .iter()
            .any(|candidate| candidate.value == current_model_item.value)
        {
            model_autocomplete_items.push(current_model_item);
        }
        let mut scoped_model_options = autocomplete_models
            .iter()
            .map(|record| ScopedModelOption {
                provider: record.provider.clone(),
                model_id: record.id.clone(),
                name: record.name.clone(),
            })
            .collect::<Vec<_>>();
        let current_scope_option = ScopedModelOption {
            provider: provider.id().to_owned(),
            model_id: model.clone(),
            name: model_record
                .as_ref()
                .map_or_else(|| model.clone(), |record| record.name.clone()),
        };
        if !scoped_model_options
            .iter()
            .any(|option| option.key() == current_scope_option.key())
        {
            scoped_model_options.push(current_scope_option);
        }
        let base_url = args.base_url.clone().or(auth.base_url);
        let api_key = auth.api_key;
        let mut request_options = auth.request_options;
        vanora_settings.apply_provider_retry_options(&mut request_options);
        if provider.is_builtin() {
            // The catalog this session resolved came from the cache above, so the refresh only
            // changes later lookups. Refreshing before the first frame would hold the UI for up to
            // the refresh timeout on a cold or slow network.
            let catalog_provider = provider.id().to_owned();
            let catalog_key = (!api_key.is_empty()).then(|| api_key.clone());
            let catalog_base = base_url.clone();
            tokio::spawn(async move {
                vanora_core::refresh_provider_model_catalog(
                    &catalog_provider,
                    catalog_key.as_deref(),
                    catalog_base.as_deref(),
                )
                .await;
            });
        }
        let thinking_selection = args
            .thinking
            .map(ThinkingArg::selection)
            .or_else(|| {
                args.resume.is_none().then(|| {
                    vanora_settings.default_thinking_selection_for_model(provider.id(), &model)
                })?
            })
            .unwrap_or(ThinkingSelection::Unspecified);
        let session_defaults = vanora_settings.session_defaults_for_model(provider.id(), &model);
        let project_agent_dir = tool_dir.join(".vanora").join("agents");
        let agent_user_dir = user_agent_dir()?;
        let mut plugin_manager = PluginManager::empty();
        if !args.no_plugins {
            let plugin_config = PluginLoadConfig {
                workspace: &tool_dir,
                user_config_dir: &user_config_dir,
                settings: &vanora_settings,
                cli_plugins: &args.plugins,
                trust_project: args.trust_project,
            };
            for error in load_plugins(&mut plugin_manager, &plugin_config).await {
                eprintln!("vanora-tui: plugin: {error}");
            }
        }
        let plugin_manager = Arc::new(plugin_manager);
        vanora_core::plugins::set_global_plugins(Arc::clone(&plugin_manager));
        let mut settings_prompt_paths = vanora_settings.prompt_paths();
        let mut settings_skill_paths = vanora_settings.skill_paths();
        settings_prompt_paths.extend(
            plugin_manager
                .prompt_paths()
                .into_iter()
                .map(|(_, path)| path),
        );
        settings_skill_paths.extend(
            plugin_manager
                .skill_roots()
                .into_iter()
                .map(|(_, path)| path),
        );
        let (prompt_templates, skills) = discover_prompt_resources(
            &tool_dir,
            &agent_user_dir,
            &settings_prompt_paths,
            &settings_skill_paths,
        );
        let scope_patterns = args
            .models
            .last()
            .map(|patterns| split_model_patterns(patterns))
            .or_else(|| vanora_settings.enabled_models.clone())
            .unwrap_or_default();
        let scoped_models = if scope_patterns.is_empty() {
            Vec::new()
        } else {
            let scope_providers = vanora_core::configured_chat_models_with_config(
                requested_provider_for_scope.clone(),
                args.api,
                args.api_key.clone(),
                args.base_url.as_deref(),
                Some(model_config.as_ref()),
            )
            .await?;
            let scope_records = scope_providers
                .into_iter()
                .flat_map(|provider| provider.models)
                .collect::<Vec<vanora_core::ModelRecord>>();
            let resolved = vanora_core::resolve_model_scope(&scope_patterns, &scope_records);
            for diagnostic in &resolved.diagnostics {
                eprintln!("vanora-tui: warning: {}", diagnostic.message);
            }
            resolved.models
        };
        let mut mcp = vanora_core::McpConfig::load_for_project(&tool_dir)?;
        for (plugin, path) in plugin_manager.mcp_paths() {
            match vanora_core::McpConfig::load_from_path(&path) {
                Ok(plugin_mcp) => {
                    for (name, server) in plugin_mcp.servers {
                        mcp.servers.insert(format!("{plugin}__{name}"), server);
                    }
                }
                Err(error) => eprintln!(
                    "vanora-tui: plugin {plugin} MCP config {}: {error:#}",
                    path.display()
                ),
            }
        }
        let settings = SessionSettings {
            provider: provider.clone(),
            api: args.api,
            model: model.clone(),
            api_key,
            api_key_override: args.api_key.clone(),
            base_url_override: args.base_url.clone(),
            request_options: request_options.clone(),
            thinking_selection,
            base_url,
            google_cloud_project: args
                .google_cloud_project
                .clone()
                .filter(|value| !value.is_empty())
                .or_else(|| {
                    request_options
                        .env
                        .as_ref()
                        .and_then(|values| values.get("GOOGLE_CLOUD_PROJECT"))
                        .cloned()
                        .filter(|value| !value.is_empty())
                })
                .or_else(|| {
                    request_options
                        .env
                        .as_ref()
                        .and_then(|values| values.get("GCLOUD_PROJECT"))
                        .cloned()
                        .filter(|value| !value.is_empty())
                })
                .or_else(|| {
                    env::var("GOOGLE_CLOUD_PROJECT")
                        .ok()
                        .filter(|value| !value.is_empty())
                })
                .or_else(|| {
                    env::var("GCLOUD_PROJECT")
                        .ok()
                        .filter(|value| !value.is_empty())
                }),
            google_cloud_location: args
                .google_cloud_location
                .clone()
                .filter(|value| !value.is_empty())
                .or_else(|| {
                    request_options
                        .env
                        .as_ref()
                        .and_then(|values| values.get("GOOGLE_CLOUD_LOCATION"))
                        .cloned()
                        .filter(|value| !value.is_empty())
                })
                .or_else(|| {
                    env::var("GOOGLE_CLOUD_LOCATION")
                        .ok()
                        .filter(|value| !value.is_empty())
                }),
            tool_dir: tool_dir.clone(),
            agent_user_dir,
            agent_project_dir: project_agent_dir,
            settings_skill_paths,
            settings_prompt_paths,
            store: store.clone(),
            permission_mode: args.permission_mode,
            permission_preset: args
                .permission_preset
                .as_deref()
                .map(str::parse)
                .transpose()
                .map_err(|error| anyhow::anyhow!("{error}"))?,
            sandbox_mode: args
                .sandbox_mode
                .as_deref()
                .map(str::parse)
                .transpose()
                .map_err(|error| anyhow::anyhow!("{error}"))?,
            approval_policy: args
                .approval_policy
                .as_deref()
                .map(str::parse)
                .transpose()
                .map_err(|error| anyhow::anyhow!("{error}"))?,
            auto_review: args.auto_review.then_some(true),
            mcp,
            prompt_templates,
            skills,
            scoped_models,
            session_defaults,
            task_completion_notification_mode: vanora_settings.task_completion_notification_mode,
            settings: Arc::new(vanora_settings.clone()),
        };
        let display_api = args
            .api
            .or_else(|| model_record.as_ref()?.api.parse::<ProviderApi>().ok())
            .or_else(|| provider.chat_apis().first().copied());
        let (session, resumed_transcript, resumed_prompts) = match args.resume {
            Some(id) => {
                let config = settings.run_config();
                let session = if explicit_tool_dir {
                    AgentSession::resume_with_tool_dir(config, store.clone(), id)?
                } else {
                    AgentSession::resume(config, store.clone(), id)?
                };
                let (transcript, prompts) = match &resumed_snapshot {
                    Some((snapshot_id, snapshot)) if *snapshot_id == id => (
                        transcript_from_snapshot(snapshot)?,
                        user_prompts_from_snapshot(snapshot)?,
                    ),
                    _ => {
                        let snapshot = store.load(id)?;
                        (
                            transcript_from_snapshot(&snapshot)?,
                            user_prompts_from_snapshot(&snapshot)?,
                        )
                    }
                };
                (session, Some(transcript), prompts)
            }
            None => (settings.create_session()?, None, Vec::new()),
        };
        let tab = Tab::new(NewTabParams {
            id: 1,
            session,
            settings: settings.clone(),
            provider: provider.clone(),
            api: display_api,
            model: model.clone(),
            model_autocomplete_items: model_autocomplete_items.clone(),
            thinking_autocomplete_items: thinking_autocomplete_items.clone(),
            scoped_model_options: scoped_model_options.clone(),
            keymap: keymap.clone(),
            event_tx: event_tx.clone(),
        });
        (
            SessionMode::Local(Box::new(LocalSessionMode {
                settings,
                provider,
                api: display_api,
                model,
                model_autocomplete_items,
                thinking_autocomplete_items,
                scoped_model_options,
                keymap,
                signed_out,
                login_model: None,
                cli_plugins: (!args.no_plugins).then(|| args.plugins.clone()),
                closing_sessions: Arc::default(),
                pending_sessions: Arc::default(),
            })),
            tab,
            resumed_transcript,
            resumed_prompts,
        )
    };
    let tui_plugin_workspace = args.tool_dir();
    let tui_plugin_config_dir = if args.no_plugins {
        None
    } else {
        user_config_dir().ok()
    };
    let load_tui_plugins = || {
        let trust_project = project_trust_decision(
            preferences::current().default_project_trust,
            interactive,
            explicit_project_trust,
            args.no_plugins,
        ) == ProjectTrustDecision::Trust;
        tui_plugin_config_dir.as_ref().map_or_else(
            || (Arc::new(tui_plugins::Catalog::default()), Vec::new()),
            |config_dir| {
                tui_plugins::Catalog::load(
                    &tui_plugin_workspace,
                    config_dir,
                    &args.plugins,
                    trust_project,
                )
            },
        )
    };
    let (mut tui_plugin_catalog, plugin_diagnostics) = load_tui_plugins();
    for warning in &plugin_diagnostics {
        eprintln!("vanora-tui: {warning}");
    }
    let mut hosts = hosts::Hosts::new(host_profiles, &initial_tab, mode);
    let termination_signal = TerminationSignal::new()?;
    let session = TerminalSession::enter(
        TerminalOptions {
            mode: tui_mode.into(),
            show_hardware_cursor: preferences::current().show_hardware_cursor,
            clear_on_shrink: preferences::current().clear_on_shrink,
        },
        ProgramStatusReporter::default(),
    )?;
    let terminal_io = session.terminal_io();
    let terminal_io_for_listener = terminal_io.clone();
    let termination_listener = tokio::spawn(async move {
        let exit_code = termination_signal.wait().await.unwrap_or(1);
        terminal_io_for_listener.restore();
        // The main loop may be awaiting a non-cancellable async action. Exit
        // here so a consumed OS signal cannot leave the restored TUI running.
        std::process::exit(exit_code);
    });
    let mut tabs = vec![initial_tab];
    tabs[0].app.host_autocomplete_items = Arc::clone(&hosts.autocomplete);
    if let Some(transcript) = resumed_transcript {
        tabs[0]
            .app
            .transcript
            .merge_history_after_header(transcript);
    }
    for prompt in resumed_prompts {
        tabs[0].app.add_prompt_history(&prompt);
    }
    tabs[0].app.set_prompt(prompt);
    if let Some(warning) = plugin_diagnostics.first() {
        tabs[0]
            .app
            .set_flash(sanitize_single_line(warning), Duration::from_secs(8));
    }
    let mut active_tab = 0usize;
    let mut next_tab_id = 2usize;
    let mut next_agent_setting_sync_id = 1_u64;
    let mut deferred_events = VecDeque::new();
    let mut terminal_events = TerminalEvents::new(terminal_colors::take_pending_input());
    let mut terminal = TerminalRuntime::new(&terminal_io)?;
    let mut clock = FrameClock::new();
    let mut dirty = true;
    let mut last_rows = DrawnRows::default();
    // The scroll offsets of the last iteration, so a scroll from any source keeps the `Auto`
    // scrollbar on screen for a moment.
    let mut painted_scroll = (
        tabs[active_tab].app.scroll_from_bottom,
        tabs[active_tab].app.todos_scroll_from_bottom,
        tabs[active_tab].app.goal_scroll_from_bottom,
        tabs[active_tab].app.info_page_scroll_from_bottom,
    );
    let mut seen_generation = terminal_io.generation();
    // The environment does not change while the TUI runs, so the protocol is detected once and
    // the same value decides both how a frame is painted and which sequences follow it.
    let image_protocol = ImageProtocol::detect();
    let mut image_painter = ImagePainter::new(image_protocol);
    // Input polling and the spinner share the old 50 ms ticker cadence.
    const TICK: Duration = Duration::from_millis(50);
    /// How long an idle loop sleeps when nothing is animating; terminal input wakes it sooner.
    const IDLE_WAIT: Duration = Duration::from_secs(1);
    let mut last_animation = Instant::now();
    // The loop paints dozens of frames per second, so the terminal size is read once and kept
    // current from the resize events instead of asking the terminal on every iteration.
    let (mut width, mut height) = terminal::size().context("read terminal size")?;
    // A window being dragged to a new size reports every size it passes through, and each width
    // lays the whole transcript out again. The first size of a resize is laid out at once; the
    // sizes that follow it within `RESIZE_SETTLE` keep that layout until the size has stopped
    // changing for that long, and the transcript is then laid out at the size the resize ended on.
    const RESIZE_SETTLE: Duration = Duration::from_millis(120);
    let mut last_resize: Option<Instant> = None;
    let mut resize_hold_until: Option<Instant> = None;
    // A theme edit is a file the user saves while the TUI runs, so the file is checked for a
    // change at this pace rather than on every frame.
    const THEME_CHECK: Duration = Duration::from_secs(1);
    let mut last_theme_check = Instant::now();

    // The batch of terminal events below can end the session (`Action::Quit`, a closed tab), and
    // that has to leave the loop instead of only the batch.
    'session: loop {
        let mut changed = false;
        let more_worker_events =
            drain_worker_events(&mut deferred_events, &mut event_rx, |tab_id, event| {
                if let UiEvent::TabResumed { result, .. } = event {
                    place_loaded_resume(
                        &mut tabs,
                        &mut active_tab,
                        &mut next_tab_id,
                        hosts.primary(),
                        &event_tx,
                        tab_id,
                        *result,
                    );
                } else if let UiEvent::RemoteTabReady { result } = event {
                    place_remote_tab(&mut tabs, &mut active_tab, tab_id, *result, &event_tx);
                } else if let UiEvent::LanPairingFinished { result } = event {
                    hosts.finish_pair(tab_id, result, &mut tabs, &mut next_tab_id, &event_tx);
                } else if let UiEvent::HostTabOpened { name, result } = event {
                    hosts.finish_open(name, tab_id, *result, &mut tabs, &mut active_tab, &event_tx);
                } else if let UiEvent::BranchedTabReady { result, prompt, .. } = event {
                    place_branched_tab(
                        &mut tabs,
                        &mut active_tab,
                        &mut next_tab_id,
                        hosts.primary(),
                        &event_tx,
                        tab_id,
                        *result,
                        prompt,
                    );
                } else {
                    dispatch_worker_event_with_notification(
                        &mut tabs,
                        tab_id,
                        event,
                        !terminal_io.is_terminal_focused(),
                        &event_tx,
                    );
                }
                changed = true;
            });
        for tab in &mut tabs {
            tui_plugins::bind(tab, &tui_plugin_catalog);
            if !Arc::ptr_eq(&tab.app.host_autocomplete_items, &hosts.autocomplete) {
                tab.app.host_autocomplete_items = Arc::clone(&hosts.autocomplete);
            }
            if tab.app.pending_paste_autocomplete {
                tab.app.pending_paste_autocomplete = false;
                let tab_id = tab.id;
                let autocomplete_root = tab.autocomplete_root.clone();
                schedule_prompt_autocomplete(
                    &mut tab.app,
                    tab_id,
                    autocomplete_root,
                    &event_tx,
                    false,
                );
                // Scheduling can drop the menu and rewrite the prompt row, so a
                // frame with that state has to be painted even though no key or
                // worker event caused it.
                changed = true;
            }
        }
        for tab in &mut tabs {
            let login_open = tab.app.login.is_some() || crate::im_setup::is_animating(&tab.app);
            login::poll(&mut tab.app);
            if crate::im_setup::poll(&mut tab.app) {
                changed = true;
            }
            if let Some((text, label)) = crate::im_setup::take_copy_request(&mut tab.app) {
                spawn_clipboard_copy(
                    &event_tx,
                    tab.id,
                    text,
                    false,
                    ClipboardCopySource::ImSetup(label),
                );
            }
            // `poll` closes the panel and writes `app.status` when a login finishes
            // or disconnects; catching the transition here paints the last login
            // frame and the status line on the iteration that made the change.
            if login_open != tab.app.login.is_some() {
                changed = true;
            }
        }
        let now = Instant::now();
        for tab in &mut tabs {
            if tab.app.refresh_retry_status(now) {
                changed = true;
            }
        }
        let mut unresolved_agent_settings = Vec::new();
        for tab in &mut tabs {
            if tab.worker.as_ref().is_some_and(JoinHandle::is_finished) {
                if tab.app.agent_setting_sync_owner == Some(tab.id)
                    && let (Some(setting), Some(sync_id)) =
                        (tab.app.agent_setting_pending, tab.app.agent_setting_sync_id)
                    && !tab.app.agent_setting_uncertain.contains(&setting)
                {
                    unresolved_agent_settings.push((
                        tab.id,
                        UiEvent::AgentSettingFinished {
                            command: String::new(),
                            sync_id,
                            setting,
                            enabled: None,
                            error: Some(format!(
                                "session worker ended while changing {}; reconnect to refresh the session state",
                                setting.label()
                            )),
                            uncertain: true,
                        },
                    ));
                }
                let task = tab.worker.take().expect("worker checked above");
                // Taking the worker means this block rewrites the tab state, the
                // status line and possibly the transcript; without a repaint the
                // spinner and "Working…" border would stay on screen forever.
                changed = true;
                match task.await {
                    Ok(Ok(())) => {
                        tab.app.model_switch_pending = false;
                        tab.app.thinking_switch_pending = false;
                        tab.app.agent_setting_pending = None;
                        tab.app.manual_compaction_pending = false;
                        tab.app.state = RunState::Unavailable;
                        tab.app.status = "Session ended · close this tab to continue".to_owned();
                    }
                    Ok(Err(error)) => {
                        tab.app.model_switch_pending = false;
                        tab.app.thinking_switch_pending = false;
                        tab.app.agent_setting_pending = None;
                        tab.app.manual_compaction_pending = false;
                        tab.app.transcript.push_str(&format!(
                            "\n[session error] {}\n",
                            sanitize_terminal_text(&format!("{error:#}"))
                        ));
                        tab.app.state = RunState::Unavailable;
                        tab.app.status =
                            "Session unavailable · close this tab to continue".to_owned();
                    }
                    Err(error) => {
                        tab.app.model_switch_pending = false;
                        tab.app.thinking_switch_pending = false;
                        tab.app.agent_setting_pending = None;
                        tab.app.manual_compaction_pending = false;
                        tab.app.transcript.push_str(&format!(
                            "\n[session task error] {}\n",
                            sanitize_terminal_text(&format!("{error:#}"))
                        ));
                        tab.app.state = RunState::Unavailable;
                        tab.app.status =
                            "Session unavailable · close this tab to continue".to_owned();
                    }
                }
                tab.app.follow_output();
            }
        }
        for (tab_id, event) in unresolved_agent_settings {
            dispatch_worker_event_with_notification(
                &mut tabs,
                tab_id,
                event,
                !terminal_io.is_terminal_focused(),
                &event_tx,
            );
            // These settings events are generated here rather than received from a
            // worker channel, so nothing else marks the frame dirty.
            changed = true;
        }

        if now.saturating_duration_since(last_theme_check) >= THEME_CHECK {
            last_theme_check = now;
            if let Some(message) = theme::reload_if_changed() {
                tabs[active_tab].app.status = message;
                changed = true;
            }
        }
        if tabs.iter().any(|tab| tab.app.login.is_some()) {
            changed = true;
        }

        for terminal_event in terminal_events.drain()? {
            // Every terminal event repaints the frame, except a left drag that repeats the cell
            // or the scrollbar row the pointer already covers, and a pointer move that stays in
            // the cell it already landed on: those paint the frame that is already on screen.
            changed |= !repeats_pointer_cell(&terminal_event, &tabs[active_tab].app)
                && !repeats_transcript_drag(
                    &terminal_event,
                    &tabs[active_tab].app,
                    &last_rows.transcript,
                );
            let app = &mut tabs[active_tab].app;
            if matches!(
                &terminal_event,
                Event::Key(_) | Event::Mouse(_) | Event::Paste(_)
            ) && let Some(browser) = &mut app.history_search
            {
                match browser.handle_event(terminal_event, &app.keymap.current()) {
                    history_search::BrowserAction::Continue => {}
                    history_search::BrowserAction::Close => app.history_search = None,
                    history_search::BrowserAction::Resume(id) => {
                        app.history_search = None;
                        let mode = hosts.mode(&tabs[active_tab]);
                        mode.request_resume(
                            &mut tabs,
                            &mut active_tab,
                            SessionResumeTarget::Id(id),
                            &mut next_tab_id,
                            &event_tx,
                        );
                    }
                }
                changed = true;
                continue;
            }
            tui_plugins::bind(&mut tabs[active_tab], &tui_plugin_catalog);
            if tui_plugins::dispatch(&mut tabs[active_tab].app, &terminal_event) {
                continue;
            }
            // Hit rows are the ones the terminal is currently showing.
            let tool_detail_rows = &last_rows.tool_details;
            let thinking_run_rows = &last_rows.thinking_runs;
            let summary_card_rows = &last_rows.summary_cards;
            let tab_hits = &last_rows.tabs;
            let transcript_rows = &last_rows.transcript;
            let hyperlink_hits = &last_rows.hyperlinks;
            let jump_to_latest_hit = last_rows.jump_to_latest;
            let search_buttons = &last_rows.search_buttons;
            match terminal_event {
                Event::FocusGained => {
                    terminal_io.set_terminal_focused(true);
                }
                Event::FocusLost => {
                    terminal_io.set_terminal_focused(false);
                    // Pointer reports stop while the terminal is unfocused, so the hover it left
                    // behind ends here; an `Auto` track then fades after the hide delay.
                    set_pointer(&mut tabs[active_tab].app, &last_rows.transcript, None);
                }
                Event::Resize(columns, rows) => {
                    width = columns;
                    height = rows;
                    let resized_at = Instant::now();
                    if last_resize.is_some_and(|previous| {
                        resized_at.saturating_duration_since(previous) < RESIZE_SETTLE
                    }) {
                        resize_hold_until = Some(resized_at + RESIZE_SETTLE);
                    }
                    last_resize = Some(resized_at);
                }
                Event::Key(key)
                    if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) =>
                {
                    let tab = &mut tabs[active_tab];
                    if tab.session_store.is_some()
                        && prompt_editor_active(&tab.app)
                        && tab
                            .app
                            .keymap
                            .current()
                            .matches(&key, keymap::HISTORY_SEARCH)
                    {
                        history_search::open(tab, &event_tx);
                        continue;
                    }
                    if !Arc::ptr_eq(
                        &tabs[active_tab].app.host_autocomplete_items,
                        &hosts.autocomplete,
                    ) {
                        tabs[active_tab].app.host_autocomplete_items =
                            Arc::clone(&hosts.autocomplete);
                    }
                    if key.code == KeyCode::Esc {
                        tabs[active_tab].app.transcript_selection = None;
                        tabs[active_tab].app.transcript_autoscroll = None;
                    }
                    let input_width = prompt_input_width(
                        &tabs[active_tab].app,
                        editor_width(&tabs[active_tab].app, width),
                    );
                    let tab_id = tabs[active_tab].id;
                    let autocomplete_root = tabs[active_tab].autocomplete_root.clone();
                    let host_action = hosts::handle_picker_key(&mut tabs[active_tab].app, key);
                    let login_handled =
                        host_action.is_none() && login::handle_key(&mut tabs[active_tab].app, key);
                    let im_handled = host_action.is_none()
                        && !login_handled
                        && crate::im_setup::handle_key(&mut tabs[active_tab].app, key);
                    let panel_handled = host_action.is_some() || login_handled || im_handled;
                    let autocomplete_action = if panel_handled {
                        None
                    } else {
                        handle_prompt_autocomplete_key(&mut tabs[active_tab].app, key)
                    };
                    let autocomplete_handled = autocomplete_action.is_some();
                    let explicit_tab_autocomplete = !panel_handled
                        && autocomplete_action.is_none()
                        && tabs[active_tab]
                            .app
                            .keymap
                            .current()
                            .matches(&key, keymap::INPUT_TAB)
                        && prompt_editor_active(&tabs[active_tab].app)
                        && tabs[active_tab].app.theme_picker.is_none()
                        && extract_prompt_tab_autocomplete_key(
                            &tabs[active_tab].app.prompt,
                            tabs[active_tab].app.prompt_cursor_byte(),
                            CommandAccess::from(&tabs[active_tab].app),
                            Some(&tabs[active_tab].app),
                        )
                        .is_some_and(|key| {
                            !matches!(
                                &key.context,
                                PromptAutocompleteContext::Path
                                    | PromptAutocompleteContext::FilePath
                            ) || autocomplete_root.is_some()
                        });
                    let action = if let Some(action) = host_action {
                        action
                    } else if panel_handled {
                        Action::None
                    } else if let Some(action) = autocomplete_action {
                        action
                    } else if explicit_tab_autocomplete {
                        schedule_prompt_autocomplete(
                            &mut tabs[active_tab].app,
                            tab_id,
                            autocomplete_root.clone(),
                            &event_tx,
                            true,
                        );
                        Action::None
                    } else {
                        handle_key(&mut tabs[active_tab].app, key, input_width)
                    };
                    if !matches!(&action, Action::None) {
                        tabs[active_tab].app.cancel_prompt_autocomplete();
                    } else if !panel_handled && !autocomplete_handled && !explicit_tab_autocomplete
                    {
                        schedule_prompt_autocomplete(
                            &mut tabs[active_tab].app,
                            tab_id,
                            autocomplete_root,
                            &event_tx,
                            false,
                        );
                    }
                    if let Action::OpenHost(name) = action {
                        let app = &mut tabs[active_tab].app;
                        app.clear_prompt_text();
                        app.cursor = 0;
                        hosts
                            .open(
                                name,
                                &mut tabs,
                                &mut active_tab,
                                &mut next_tab_id,
                                &event_tx,
                            )
                            .await;
                        continue;
                    }
                    if let Action::PairHost(link) = action {
                        hosts.begin_pair(link, &mut tabs[active_tab], &event_tx);
                        continue;
                    }
                    if let Action::OpenRemote = action {
                        let app = &mut tabs[active_tab].app;
                        app.clear_prompt_text();
                        app.host_picker = Some(hosts::HostPicker::RemoteMenu { selected: 0 });
                        continue;
                    }
                    if let Action::HostOnLan = action {
                        hosts::begin_hosting(start_lan_host, &mut tabs[active_tab], &event_tx);
                        continue;
                    }
                    if let Action::CopyLanPairingCode(code) = action {
                        spawn_clipboard_copy(
                            &event_tx,
                            tab_id,
                            code,
                            false,
                            ClipboardCopySource::LanPairingCode,
                        );
                        continue;
                    }
                    let mode = hosts.mode_mut(&tabs[active_tab]);
                    match action {
                        Action::Quit => break 'session,
                        Action::Submit(submission) => {
                            let submitted = &submission.text;
                            // Pi records every submitted text, commands included, before it
                            // dispatches it. Up/Down then steps through the sent messages.
                            tabs[active_tab].app.add_prompt_history(submitted);
                            if let Some(task_id) = tabs[active_tab].app.subagent_steer.take() {
                                let _ = tabs[active_tab].setting_tx.send(
                                    SessionSettingRequest::SubagentMessage {
                                        task_id,
                                        message: submitted.clone(),
                                    },
                                );
                                tabs[active_tab].app.status = "Steering subagent…".to_owned();
                                tabs[active_tab].app.clear_prompt_text();
                                tabs[active_tab].app.cursor = 0;
                                continue;
                            }
                            if tui_plugins::execute(
                                &mut tabs[active_tab],
                                mode,
                                submitted,
                                &event_tx,
                            ) {
                                continue;
                            }
                            let reload_plugins = submitted.trim() == "/reload"
                                && reload_block_reason(&tabs[active_tab].app).is_none();
                            let outcome = submission.dispatch(CommandContext {
                                tabs: &mut tabs,
                                active_tab,
                                mode,
                                event_tx: &event_tx,
                                next_agent_setting_sync_id: &mut next_agent_setting_sync_id,
                            });
                            if reload_plugins
                                && outcome == SubmissionOutcome::Handled
                                && tui_plugin_config_dir.is_some()
                            {
                                for tab in &mut tabs {
                                    tui_plugins::unload(&mut tab.app);
                                }
                                let (catalog, warnings) = load_tui_plugins();
                                tui_plugin_catalog = catalog;
                                tui_plugins::bind(&mut tabs[active_tab], &tui_plugin_catalog);
                                if !warnings.is_empty() {
                                    let app = &mut tabs[active_tab].app;
                                    let warning = format!(
                                        " · {}",
                                        sanitize_single_line(&warnings.join(" · "))
                                    );
                                    app.set_flash(
                                        sanitize_single_line(&warnings[0]),
                                        Duration::from_secs(8),
                                    );
                                    app.status.push_str(&warning);
                                    if let Some(status) = &mut app.reload_status_pending {
                                        status.push_str(&warning);
                                    }
                                }
                            }
                            let prompt = match outcome {
                                SubmissionOutcome::PreparedPrompt(prompt) => prompt,
                                _ => submitted,
                            };
                            if outcome == SubmissionOutcome::Handled {
                                tabs[active_tab].app.follow_output();
                            } else if outcome == SubmissionOutcome::Blocked {
                                clear_submitted_command(&mut tabs[active_tab].app, submitted);
                            } else if tabs[active_tab].app.has_pending_session_operation() {
                                tabs[active_tab].app.status =
                                    "Wait for the current session operation to finish before submitting"
                                        .to_owned();
                            } else if tabs[active_tab].app.is_view_only() {
                                tabs[active_tab].app.status =
                                    "View-only guest · prompts are disabled".to_owned();
                            } else if tabs[active_tab].app.state == RunState::Running {
                                tabs[active_tab].app.status =
                                    "While running, use /steer <message> or /follow-up <message>"
                                        .to_owned();
                                tabs[active_tab].app.follow_output();
                            } else if matches!(mode, SessionMode::Remote(_))
                                && let Some(error) = remote_prompt_size_error(
                                    prompt,
                                    &tabs[active_tab].app.pending_images,
                                )
                            {
                                tabs[active_tab].app.status = error;
                                tabs[active_tab].app.follow_output();
                            } else {
                                let pending_images = tabs[active_tab].app.pending_images.clone();
                                let prompt_request = TuiPrompt {
                                    text: prompt.to_owned(),
                                    images: pending_images.clone(),
                                };
                                let remote = matches!(mode, SessionMode::Remote(_));
                                let sent = send_prompt(&tabs[active_tab], remote, prompt_request);
                                if sent {
                                    tabs[active_tab].app.notification_prompt =
                                        Some(prompt.to_owned());
                                    tabs[active_tab].app.notification_assistant_text = None;
                                    tabs[active_tab].app.uncertain_queue_drafts.clear();
                                    if matches!(mode, SessionMode::Remote(_)) {
                                        tabs[active_tab].app.pending_remote_prompt =
                                            Some(PendingRemotePrompt {
                                                text: prompt.to_owned(),
                                                image_count: pending_images.len(),
                                            });
                                    }
                                    let attached = if pending_images.is_empty() {
                                        String::new()
                                    } else {
                                        format!(" [{} image(s) attached]", pending_images.len())
                                    };
                                    append_submitted_prompt(
                                        &mut tabs[active_tab].app.transcript,
                                        prompt,
                                        &attached,
                                    );
                                    tabs[active_tab].app.pending_images.clear();
                                    tabs[active_tab].app.pending_image_source_bytes = 0;
                                    if !prompt.is_empty()
                                        && tabs[active_tab].app.session_name.is_none()
                                        && tabs[active_tab].title.starts_with("Session ")
                                    {
                                        tabs[active_tab].set_session_title(prompt);
                                    }
                                    tabs[active_tab].app.state = RunState::Running;
                                    tabs[active_tab].app.status = if pending_images.is_empty() {
                                        "Starting agent…".to_owned()
                                    } else {
                                        format!(
                                            "Starting agent · sending {} image(s)…",
                                            pending_images.len()
                                        )
                                    };
                                    tabs[active_tab].app.follow_output();
                                    tabs[active_tab].app.clear_prompt_text();
                                    tabs[active_tab].app.cursor = 0;
                                    tabs[active_tab].app.reset_prompt_undo_after_submit();
                                } else {
                                    tabs[active_tab].app.state = RunState::Unavailable;
                                    tabs[active_tab].app.status =
                                        "Session unavailable · press Esc or q to close".to_owned();
                                }
                            }
                            // Command handlers that bail out before touching the
                            // editor leave the submitted text in place; clear it
                            // unless the handler replaced it, e.g. `/goal edit`
                            // prefills the objective into the prompt.
                            if submitted.starts_with('/') && !tabs[active_tab].app.rename_prefill {
                                clear_submitted_command(&mut tabs[active_tab].app, submitted);
                            }
                            if let Some(target) = tabs[active_tab].app.pending_resume_session.take()
                            {
                                mode.request_resume(
                                    &mut tabs,
                                    &mut active_tab,
                                    target,
                                    &mut next_tab_id,
                                    &event_tx,
                                );
                            }
                        }
                        Action::SubmitBash {
                            command,
                            exclude_from_context,
                        } => {
                            let setting_tx = tabs[active_tab].setting_tx.clone();
                            if setting_tx
                                .send(SessionSettingRequest::Bash {
                                    command: command.clone(),
                                    exclude_from_context,
                                })
                                .is_ok()
                            {
                                tabs[active_tab].app.bash_running = true;
                                tabs[active_tab].app.status = format!("Running `{command}`…");
                                let history = format!(
                                    "{}{command}",
                                    if exclude_from_context { "!!" } else { "!" }
                                );
                                tabs[active_tab].app.add_prompt_history(&history);
                                tabs[active_tab].app.clear_prompt_text();
                                tabs[active_tab].app.cursor = 0;
                                tabs[active_tab].app.reset_prompt_undo_after_submit();
                            } else {
                                tabs[active_tab].app.status =
                                    "Session unavailable · command was not sent".to_owned();
                            }
                        }
                        Action::Cancel => {
                            if tabs[active_tab].app.is_view_only() {
                                tabs[active_tab].app.status =
                                    "View-only guest · cancellation is disabled".to_owned();
                            } else if tabs[active_tab].app.bash_running {
                                tabs[active_tab].bash_control.abort_bash();
                                // Keep the exit hint visible through the abort.
                                tabs[active_tab].app.status =
                                    "Interrupting command · Ctrl+C again to exit".to_owned();
                            } else if tabs[active_tab].cancel_tx.send_replace(CancelCommand::User)
                                != CancelCommand::Shutdown
                            {
                                tabs[active_tab].app.clear_retry_status();
                                tabs[active_tab].app.abandon_interactions();
                                tabs[active_tab].app.state = RunState::Cancelling;
                                tabs[active_tab].app.status =
                                    "Interrupting current request…".to_owned();
                            }
                        }
                        Action::Respond(response) => {
                            if tabs[active_tab].app.is_view_only() {
                                tabs[active_tab].app.status =
                                    "View-only guest · interactions cannot be answered".to_owned();
                            } else if let Some(reply) =
                                tabs[active_tab].app.respond_to_interaction(response)
                            {
                                let delivered = tabs[active_tab]
                                    .remote_interaction_tx
                                    .as_ref()
                                    .is_some_and(|sender| sender.send(reply).is_ok());
                                if !delivered {
                                    tabs[active_tab].app.status =
                                        "Remote interaction channel is unavailable".to_owned();
                                }
                            }
                        }
                        Action::NewTab => {
                            open_new_tab(
                                &mut tabs,
                                &mut active_tab,
                                mode,
                                &event_tx,
                                &mut next_tab_id,
                            )
                            .await;
                        }
                        Action::ResumeTab(session_id) => mode.request_resume(
                            &mut tabs,
                            &mut active_tab,
                            SessionResumeTarget::Id(session_id),
                            &mut next_tab_id,
                            &event_tx,
                        ),
                        Action::Suspend => {
                            #[cfg(unix)]
                            {
                                session.terminal_io().restore();
                                let pid = std::process::id().to_string();
                                let _ = std::process::Command::new("kill")
                                    .args(["-TSTP", &pid])
                                    .status();
                                session.reenter(preferences::current().show_hardware_cursor)?;
                            }
                            #[cfg(not(unix))]
                            {
                                tabs[active_tab].app.status =
                                    "Suspend is not supported on this platform".to_owned();
                            }
                        }
                        Action::CopyLastMessage => {
                            let tab_id = tabs[active_tab].id;
                            let session_reader = tabs[active_tab].session_reader.clone();
                            handle_tui_copy_command(
                                &mut tabs[active_tab].app,
                                session_reader.as_ref(),
                                "/copy",
                                tab_id,
                                &event_tx,
                            );
                        }
                        Action::CopyTranscriptSelection => {
                            let tab_id = tabs[active_tab].id;
                            // The explicit copy supersedes a copy still waiting to settle.
                            tabs[active_tab].app.pending_selection_copy = None;
                            let text = tabs[active_tab]
                                .app
                                .transcript_selection
                                .and_then(|selection| transcript_rows.selected_text(&selection))
                                .filter(|text| !text.trim().is_empty());
                            match text {
                                Some(text) => {
                                    tabs[active_tab].app.status =
                                        "Copying transcript selection…".to_owned();
                                    spawn_clipboard_copy(
                                        &event_tx,
                                        tab_id,
                                        text,
                                        false,
                                        ClipboardCopySource::TranscriptSelection,
                                    );
                                    // A copied selection is done with: its highlight goes.
                                    tabs[active_tab].app.transcript_selection = None;
                                }
                                // The selection outlived the rows it was dragged over, so the key
                                // falls back to the message it copies without a selection.
                                None => {
                                    let session_reader = tabs[active_tab].session_reader.clone();
                                    handle_tui_copy_command(
                                        &mut tabs[active_tab].app,
                                        session_reader.as_ref(),
                                        "/copy",
                                        tab_id,
                                        &event_tx,
                                    );
                                }
                            }
                        }
                        Action::CopyCardSelection => {
                            let tab_id = tabs[active_tab].id;
                            tabs[active_tab].app.pending_selection_copy = None;
                            if let Some(text) = tabs[active_tab].app.selected_card_text() {
                                tabs[active_tab].app.status = "Copying card selection…".to_owned();
                                spawn_clipboard_copy(
                                    &event_tx,
                                    tab_id,
                                    text,
                                    false,
                                    ClipboardCopySource::TranscriptSelection,
                                );
                            }
                            // A copied selection is done with: its highlight goes.
                            tabs[active_tab].app.card_selection = None;
                        }
                        Action::CopyPathSelection => {
                            let tab_id = tabs[active_tab].id;
                            let app = &mut tabs[active_tab].app;
                            app.pending_selection_copy = None;
                            if let Some(path) = app.band_path_selection.take() {
                                app.status = "Copying path…".to_owned();
                                spawn_clipboard_copy(
                                    &event_tx,
                                    tab_id,
                                    path,
                                    false,
                                    ClipboardCopySource::TranscriptSelection,
                                );
                            }
                        }
                        Action::RunCommand(command) => {
                            PromptSubmission::new(command.to_owned()).dispatch(CommandContext {
                                tabs: &mut tabs,
                                active_tab,
                                mode,
                                event_tx: &event_tx,
                                next_agent_setting_sync_id: &mut next_agent_setting_sync_id,
                            });
                        }
                        Action::CopyPromptSelection => {
                            let tab_id = tabs[active_tab].id;
                            tabs[active_tab].app.pending_selection_copy = None;
                            let text = tabs[active_tab]
                                .app
                                .selected_prompt_text()
                                .filter(|text| !text.trim().is_empty());
                            match text {
                                Some(text) => {
                                    tabs[active_tab].app.status =
                                        "Copying prompt selection…".to_owned();
                                    spawn_clipboard_copy(
                                        &event_tx,
                                        tab_id,
                                        text,
                                        false,
                                        ClipboardCopySource::TranscriptSelection,
                                    );
                                    tabs[active_tab].app.prompt_selection = None;
                                }
                                // The selection covered no text, so the key falls back to the
                                // message it copies without a selection.
                                None => {
                                    let session_reader = tabs[active_tab].session_reader.clone();
                                    handle_tui_copy_command(
                                        &mut tabs[active_tab].app,
                                        session_reader.as_ref(),
                                        "/copy",
                                        tab_id,
                                        &event_tx,
                                    );
                                }
                            }
                        }
                        Action::CopyPromptInput => {
                            let tab_id = tabs[active_tab].id;
                            handle_prompt_input_copy(&mut tabs[active_tab].app, tab_id, &event_tx);
                        }
                        Action::RenameSession { session_id, name } => match &*mode {
                            SessionMode::Local(local) => rename_picked_session(
                                &mut tabs,
                                active_tab,
                                &local.settings.store,
                                session_id,
                                &name,
                            ),
                            SessionMode::Remote(_) => {
                                tabs[active_tab].app.status =
                                    "Session rename is unavailable for remote tabs".to_owned();
                            }
                        },
                        Action::DeleteSession(session_id) => match &*mode {
                            SessionMode::Local(local) => {
                                match local.delete_session(&tabs, session_id) {
                                    Ok(()) => {
                                        if let Some(picker) =
                                            tabs[active_tab].app.session_picker.as_mut()
                                        {
                                            if let Some(index) = picker
                                                .items
                                                .iter()
                                                .position(|item| item.id == session_id)
                                            {
                                                picker.items.remove(index);
                                            }
                                            picker.refilter();
                                            picker.selected = picker
                                                .selected
                                                .min(picker.filtered.len().saturating_sub(1));
                                        }
                                        tabs[active_tab].app.status =
                                            format!("Deleted session {session_id}");
                                    }
                                    Err(error) => {
                                        let message = format!(
                                            "Could not delete session: {}",
                                            sanitize_terminal_text(&format!("{error:#}"))
                                        );
                                        let app = &mut tabs[active_tab].app;
                                        app.status = message.clone();
                                        app.set_flash(message, Duration::from_secs(4));
                                    }
                                }
                            }
                            SessionMode::Remote(_) => {
                                tabs[active_tab].app.status =
                                    "Session deletion is unavailable for remote tabs".to_owned();
                            }
                        },
                        Action::SetTreeLabel { target, label } => {
                            if matches!(mode, SessionMode::Remote(_)) {
                                tabs[active_tab].app.status =
                                    "Label editing is unsupported for remote sessions".to_owned();
                            } else if tabs[active_tab]
                                .setting_tx
                                .send(SessionSettingRequest::EntryLabel { target, label })
                                .is_err()
                            {
                                tabs[active_tab].app.status =
                                    "Session unavailable · label change was not sent".to_owned();
                            }
                        }
                        Action::NavigateTree {
                            target,
                            summarize,
                            custom_instructions,
                        } => {
                            if tabs[active_tab]
                                .setting_tx
                                .send(SessionSettingRequest::NavigateTree {
                                    target,
                                    summarize,
                                    custom_instructions,
                                })
                                .is_err()
                            {
                                tabs[active_tab].app.status =
                                    "Session unavailable · tree navigation was not requested"
                                        .to_owned();
                            } else {
                                tabs[active_tab].app.status = if summarize {
                                    "Summarizing branch and navigating…".to_owned()
                                } else {
                                    "Navigating session tree…".to_owned()
                                };
                            }
                        }
                        Action::OpenTree => {
                            let session_id = tabs[active_tab].session_id;
                            let tab_id = tabs[active_tab].id;
                            match &*mode {
                                SessionMode::Local(_) => {
                                    let reader = tabs[active_tab].session_reader.clone();
                                    request_branch_tree(
                                        &mut tabs[active_tab].app,
                                        tab_id,
                                        reader,
                                        session_id,
                                        &event_tx,
                                    );
                                }
                                SessionMode::Remote(_) => {
                                    if tabs[active_tab]
                                        .setting_tx
                                        .send(SessionSettingRequest::LoadTree)
                                        .is_ok()
                                    {
                                        tabs[active_tab].app.status =
                                            "Loading remote session tree…".to_owned();
                                    } else {
                                        tabs[active_tab].app.status =
                                            "Remote session unavailable · tree was not requested"
                                                .to_owned();
                                    }
                                }
                            }
                        }
                        Action::OpenFork => {
                            let session_id = tabs[active_tab].session_id;
                            let tab_id = tabs[active_tab].id;
                            handle_tui_fork_command(
                                &mut tabs[active_tab].app,
                                tab_id,
                                match &*mode {
                                    SessionMode::Local(local) => Some(&local.settings.store),
                                    SessionMode::Remote(_) => None,
                                },
                                session_id,
                                &event_tx,
                                "/fork",
                            );
                        }
                        Action::OpenResume => {
                            let tab = &tabs[active_tab];
                            let current_dir = tab.autocomplete_root.clone();
                            let session_id = tab
                                .session_id
                                .or_else(|| tab.remote_session_id.as_deref()?.parse().ok());
                            let tab_id = tab.id;
                            handle_tui_resume_command(
                                &mut tabs[active_tab].app,
                                tab_id,
                                match &*mode {
                                    SessionMode::Local(local) => {
                                        ResumeListSource::Local(&local.settings.store)
                                    }
                                    SessionMode::Remote(remote) => {
                                        ResumeListSource::Remote(&remote.client)
                                    }
                                },
                                current_dir,
                                session_id,
                                &event_tx,
                                "/resume",
                            );
                        }
                        Action::CloseTab => {
                            if close_tab_at(
                                active_tab,
                                &mut tabs,
                                &mut active_tab,
                                mode,
                                &event_tx,
                                &mut event_rx,
                                &mut deferred_events,
                                &mut next_tab_id,
                            )
                            .await?
                            {
                                break 'session;
                            }
                        }
                        Action::NextTab => {
                            active_tab = (active_tab + 1) % tabs.len();
                            reset_double_key_timers(&mut tabs[active_tab].app);
                        }
                        Action::PreviousTab => {
                            active_tab = active_tab.checked_sub(1).unwrap_or(tabs.len() - 1);
                            reset_double_key_timers(&mut tabs[active_tab].app);
                        }
                        Action::CycleModel(direction) => {
                            let setting_tx = tabs[active_tab].setting_tx.clone();
                            cycle_tui_model(&mut tabs[active_tab].app, &setting_tx, direction);
                        }
                        Action::OpenModelPicker => open_model_picker(&mut tabs[active_tab].app),
                        Action::Settings(row) => {
                            let setting_tx = tabs[active_tab].setting_tx.clone();
                            let queue_control = tabs[active_tab].queue_control.clone();
                            match row {
                                SettingsRow::Model => {
                                    open_model_picker(&mut tabs[active_tab].app);
                                }
                                SettingsRow::Theme => {
                                    handle_tui_theme_command(&mut tabs[active_tab].app, "/theme");
                                }
                                SettingsRow::ModelThinking => {
                                    open_model_thinking_picker(&mut tabs[active_tab].app);
                                }
                                SettingsRow::TuiMode => {
                                    let value =
                                        app_tui_preferences(&tabs[active_tab].app).next_tui_mode();
                                    tabs[active_tab].app.status =
                                        match preferences::set_tui_mode(value) {
                                            Ok(()) => format!(
                                                "TUI mode: {} · restart to apply",
                                                value.as_str()
                                            ),
                                            Err(error) => format!(
                                                "TUI mode: {} · could not save: {}",
                                                value.as_str(),
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::FullscreenExitOutput => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_fullscreen_exit_output();
                                    tabs[active_tab].app.status =
                                        match preferences::set_fullscreen_exit_output(value) {
                                            Ok(()) => format!(
                                                "Fullscreen exit output: {}",
                                                value.as_str()
                                            ),
                                            Err(error) => format!(
                                                "Fullscreen exit output: {} · could not save: {}",
                                                value.as_str(),
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::DefaultProjectTrust => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_default_project_trust();
                                    tabs[active_tab].app.status =
                                        match preferences::set_default_project_trust(value) {
                                            Ok(()) => {
                                                format!("Default project trust: {}", value.as_str())
                                            }
                                            Err(error) => format!(
                                                "Default project trust: {} · could not save: {}",
                                                value.as_str(),
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::ThinkingLevel => {
                                    cycle_tui_thinking_level(
                                        &mut tabs[active_tab].app,
                                        &setting_tx,
                                    );
                                }
                                SettingsRow::AutoCompaction | SettingsRow::AutoRetry => {
                                    let setting = if row == SettingsRow::AutoCompaction {
                                        AutoAgentSetting::Compaction
                                    } else {
                                        AutoAgentSetting::Retry
                                    };
                                    let enabled = match setting {
                                        AutoAgentSetting::Compaction => {
                                            !tabs[active_tab].app.auto_compaction_enabled
                                        }
                                        AutoAgentSetting::Retry => {
                                            !tabs[active_tab].app.auto_retry_enabled
                                        }
                                    };
                                    let command = format!(
                                        "/{} {}",
                                        match setting {
                                            AutoAgentSetting::Compaction => "auto-compact",
                                            AutoAgentSetting::Retry => "auto-retry",
                                        },
                                        if enabled { "on" } else { "off" }
                                    );
                                    let sync_id = next_agent_setting_sync_id;
                                    if handle_tui_agent_setting_command(
                                        &mut tabs[active_tab].app,
                                        &setting_tx,
                                        &command,
                                        sync_id,
                                    ) {
                                        next_agent_setting_sync_id =
                                            next_agent_setting_sync_id.wrapping_add(1).max(1);
                                        if tabs[active_tab].app.agent_setting_sync_id
                                            == Some(sync_id)
                                            && let Some(setting) =
                                                tabs[active_tab].app.agent_setting_pending
                                        {
                                            save_agent_setting_default(
                                                &mut tabs[active_tab].app,
                                                setting,
                                                enabled,
                                            );
                                            let source_tab_id = tabs[active_tab].id;
                                            tabs[active_tab].app.agent_setting_sync_owner =
                                                Some(source_tab_id);
                                            let host = tabs[active_tab].host.clone();
                                            let remote_session_id =
                                                tabs[active_tab].remote_session_id.clone();
                                            if let Some(session_id) = remote_session_id.as_deref() {
                                                for tab in &mut tabs {
                                                    if tab.id != source_tab_id
                                                        && tab.is_remote_session(
                                                            host.as_deref(),
                                                            session_id,
                                                        )
                                                    {
                                                        tab.app.shared_agent_setting_pending =
                                                            Some(SharedAgentSettingPending {
                                                                sync_id,
                                                                setting,
                                                                owner_tab_id: source_tab_id,
                                                                uncertain: false,
                                                            });
                                                        tab.app.status = format!(
                                                            "Waiting for {} update in Tab {}",
                                                            setting.label(),
                                                            source_tab_id
                                                        );
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                SettingsRow::TaskCompletionNotifications => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_task_completion_notification_mode();
                                    tabs[active_tab].app.task_completion_notification_mode = value;
                                    tabs[active_tab].app.status =
                                        match preferences::set_task_completion_notification_mode(
                                            value,
                                        ) {
                                            Ok(()) => format!(
                                                "Task completion notifications: {}",
                                                value.as_str()
                                            ),
                                            Err(error) => format!(
                                                "Task completion notifications: {} · could not save: {}",
                                                value.as_str(),
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::SteeringMode => {
                                    let value = next_queue_mode(tabs[active_tab].app.steering_mode);
                                    handle_tui_queue_mode_command(
                                        &mut tabs[active_tab].app,
                                        queue_control.as_ref(),
                                        &setting_tx,
                                        QueueInputMode::Steer,
                                        value,
                                    );
                                }
                                SettingsRow::FollowUpMode => {
                                    let value =
                                        next_queue_mode(tabs[active_tab].app.follow_up_mode);
                                    handle_tui_queue_mode_command(
                                        &mut tabs[active_tab].app,
                                        queue_control.as_ref(),
                                        &setting_tx,
                                        QueueInputMode::FollowUp,
                                        value,
                                    );
                                }
                                SettingsRow::Transport => {
                                    let value =
                                        next_transport(tabs[active_tab].app.preferred_transport);
                                    let local_session =
                                        tabs[active_tab].remote_session_id.is_none();
                                    set_preferred_transport(
                                        &mut tabs[active_tab].app,
                                        &theme::settings_path(),
                                        &setting_tx,
                                        value,
                                        local_session,
                                    );
                                }
                                SettingsRow::InstallTelemetry => {
                                    let value = !tabs[active_tab].app.install_telemetry;
                                    let local_session =
                                        tabs[active_tab].remote_session_id.is_none();
                                    set_install_telemetry(
                                        &mut tabs[active_tab].app,
                                        &theme::settings_path(),
                                        &setting_tx,
                                        value,
                                        local_session,
                                    );
                                }
                                SettingsRow::HttpIdleTimeout => {
                                    let timeout_ms = next_http_idle_timeout(
                                        tabs[active_tab].app.http_idle_timeout_ms,
                                    );
                                    set_http_idle_timeout(
                                        &mut tabs[active_tab].app,
                                        &theme::settings_path(),
                                        timeout_ms,
                                    );
                                }
                                SettingsRow::EditorPadding => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_editor_padding_x();
                                    tabs[active_tab].app.editor_padding_x = value;
                                    tabs[active_tab].app.status =
                                        match preferences::set_editor_padding_x(value) {
                                            Ok(()) => format!("Editor padding: {value}"),
                                            Err(error) => format!(
                                                "Editor padding: {value} · could not save: {}",
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::OutputPadding => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_output_pad();
                                    tabs[active_tab].app.output_pad = value;
                                    tabs[active_tab].app.status =
                                        match preferences::set_output_pad(value) {
                                            Ok(()) => format!("Output padding: {value}"),
                                            Err(error) => format!(
                                                "Output padding: {value} · could not save: {}",
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::AutocompleteMaxVisible => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_autocomplete_max_visible();
                                    tabs[active_tab].app.autocomplete_max_visible = value;
                                    tabs[active_tab].app.status =
                                        match preferences::set_autocomplete_max_visible(value) {
                                            Ok(()) => {
                                                format!("Autocomplete max items: {value}")
                                            }
                                            Err(error) => format!(
                                                "Autocomplete max items: {value} · could not save: {}",
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::ClearOnShrink => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_clear_on_shrink();
                                    tabs[active_tab].app.status =
                                        match preferences::set_clear_on_shrink(value) {
                                            Ok(()) => {
                                                terminal_io.set_clear_on_shrink(value);
                                                format!("Clear on shrink: {}", bool_value(value))
                                            }
                                            Err(error) => format!(
                                                "Clear on shrink: {} · could not save: {}",
                                                bool_value(value),
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::HideThinking => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_hide_thinking_block();
                                    let app = &mut tabs[active_tab].app;
                                    app.show_thinking_blocks = !value;
                                    app.toggled_thinking_runs.clear();
                                    app.status = match preferences::set_hide_thinking_block(value) {
                                        Ok(()) => {
                                            format!("Hide thinking: {}", bool_value(value))
                                        }
                                        Err(error) => format!(
                                            "Hide thinking: {} · could not save: {}",
                                            bool_value(value),
                                            sanitize_terminal_text(&format!("{error:#}"))
                                        ),
                                    };
                                }
                                SettingsRow::ShowCacheMissNotices => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_show_cache_miss_notices();
                                    let app = &mut tabs[active_tab].app;
                                    app.show_cache_miss_notices = value;
                                    app.status =
                                        match preferences::set_show_cache_miss_notices(value) {
                                            Ok(()) => {
                                                format!("Cache miss notices: {}", bool_value(value))
                                            }
                                            Err(error) => format!(
                                                "Cache miss notices: {} · could not save: {}",
                                                bool_value(value),
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::QuietStartup => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_quiet_startup();
                                    tabs[active_tab].app.quiet_startup = value;
                                    tabs[active_tab].app.status =
                                        match preferences::set_quiet_startup(value) {
                                            Ok(()) => {
                                                format!("Quiet startup: {}", bool_value(value))
                                            }
                                            Err(error) => format!(
                                                "Quiet startup: {} · could not save: {}",
                                                bool_value(value),
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::DoubleEscape => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_double_escape_action();
                                    tabs[active_tab].app.double_escape_action = value;
                                    tabs[active_tab].app.status =
                                        match preferences::set_double_escape_action(value) {
                                            Ok(()) => {
                                                format!("Double-escape action: {}", value.as_str())
                                            }
                                            Err(error) => format!(
                                                "Double-escape action: {} · could not save: {}",
                                                value.as_str(),
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::TreeFilter => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_tree_filter_mode();
                                    tabs[active_tab].app.tree_filter_mode = value;
                                    tabs[active_tab].app.status =
                                        match preferences::set_tree_filter_mode(value) {
                                            Ok(()) => {
                                                format!("Tree filter: {}", value.label())
                                            }
                                            Err(error) => format!(
                                                "Tree filter: {} · could not save: {}",
                                                value.label(),
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::SkillCommands => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_enable_skill_commands();
                                    let tab = &mut tabs[active_tab];
                                    tab.app.enable_skill_commands = value;
                                    if let Some(resources) = tab.local_resources.as_ref() {
                                        tab.app.prompt_resource_items =
                                            resources.autocomplete_items(value);
                                    }
                                    tab.app.status =
                                        match preferences::set_enable_skill_commands(value) {
                                            Ok(()) => {
                                                format!("Skill commands: {}", bool_value(value))
                                            }
                                            Err(error) => format!(
                                                "Skill commands: {} · could not save: {}",
                                                bool_value(value),
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::ShowImages => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_show_images();
                                    let app = &mut tabs[active_tab].app;
                                    app.show_images = value;
                                    app.sync_image_preview_settings();
                                    app.status = match preferences::set_show_images(value) {
                                        Ok(()) => format!("Show images: {}", bool_value(value)),
                                        Err(error) => format!(
                                            "Show images: {} · could not save: {}",
                                            bool_value(value),
                                            sanitize_terminal_text(&format!("{error:#}"))
                                        ),
                                    };
                                }
                                SettingsRow::ImageWidth => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_image_width_cells();
                                    let app = &mut tabs[active_tab].app;
                                    app.image_width_cells = value;
                                    app.sync_image_preview_settings();
                                    app.status = match preferences::set_image_width_cells(value) {
                                        Ok(()) => format!("Image width: {value}"),
                                        Err(error) => format!(
                                            "Image width: {value} · could not save: {}",
                                            sanitize_terminal_text(&format!("{error:#}"))
                                        ),
                                    };
                                }
                                SettingsRow::AutoResizeImages => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_auto_resize_images();
                                    let app = &mut tabs[active_tab].app;
                                    app.auto_resize_images = value;
                                    let saved = preferences::set_auto_resize_images(value);
                                    let sent = send_image_auto_resize_request(&setting_tx, value);
                                    app.status = match (saved, sent) {
                                        (Ok(()), true) => {
                                            format!("Auto-resize images: {}", bool_value(value))
                                        }
                                        (Ok(()), false) => format!(
                                            "Auto-resize images: {} · session unavailable",
                                            bool_value(value)
                                        ),
                                        (Err(error), _) => format!(
                                            "Auto-resize images: {} · could not save: {}",
                                            bool_value(value),
                                            sanitize_terminal_text(&format!("{error:#}"))
                                        ),
                                    };
                                }
                                SettingsRow::BlockImages => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_block_images();
                                    let app = &mut tabs[active_tab].app;
                                    app.block_images = value;
                                    app.sync_image_preview_settings();
                                    app.status = match preferences::set_block_images(value) {
                                        Ok(()) => format!("Block images: {}", bool_value(value)),
                                        Err(error) => format!(
                                            "Block images: {} · could not save: {}",
                                            bool_value(value),
                                            sanitize_terminal_text(&format!("{error:#}"))
                                        ),
                                    };
                                }
                                SettingsRow::HardwareCursor => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_show_hardware_cursor();
                                    let app = &mut tabs[active_tab].app;
                                    app.show_hardware_cursor = value;
                                    app.status = match preferences::set_show_hardware_cursor(value)
                                    {
                                        Ok(()) => {
                                            format!("Show hardware cursor: {}", bool_value(value))
                                        }
                                        Err(error) => format!(
                                            "Show hardware cursor: {} · could not save: {}",
                                            bool_value(value),
                                            sanitize_terminal_text(&format!("{error:#}"))
                                        ),
                                    };
                                }
                                SettingsRow::TerminalProgress => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_show_terminal_progress();
                                    let app = &mut tabs[active_tab].app;
                                    app.show_terminal_progress = value;
                                    app.status =
                                        match preferences::set_show_terminal_progress(value) {
                                            Ok(()) => {
                                                format!("Terminal progress: {}", bool_value(value))
                                            }
                                            Err(error) => format!(
                                                "Terminal progress: {} · could not save: {}",
                                                bool_value(value),
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::Scrollbar => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_fullscreen_scrollbar();
                                    let app = &mut tabs[active_tab].app;
                                    app.scrollbar_mode = value;
                                    app.status = match preferences::set_fullscreen_scrollbar(value)
                                    {
                                        Ok(()) => {
                                            format!("Fullscreen scrollbar: {}", value.as_str())
                                        }
                                        Err(error) => format!(
                                            "Fullscreen scrollbar: {} · could not save: {}",
                                            value.as_str(),
                                            sanitize_terminal_text(&format!("{error:#}"))
                                        ),
                                    };
                                }
                                SettingsRow::CopyBehavior => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_fullscreen_copy_on_select();
                                    let app = &mut tabs[active_tab].app;
                                    app.copy_on_select = value;
                                    // A copy still waiting to settle belongs to the behavior that
                                    // was just left.
                                    app.pending_selection_copy = None;
                                    let label = copy_behavior_value(value);
                                    app.status =
                                        match preferences::set_fullscreen_copy_on_select(value) {
                                            Ok(()) => format!("Copy behavior: {label}"),
                                            Err(error) => format!(
                                                "Copy behavior: {label} · could not save: {}",
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::WheelScroll => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_fullscreen_wheel_scroll_lines();
                                    let app = &mut tabs[active_tab].app;
                                    app.wheel_scroll_lines = value;
                                    let label = match value {
                                        Some(lines) => lines.to_string(),
                                        None => "auto".to_owned(),
                                    };
                                    app.status =
                                        match preferences::set_fullscreen_wheel_scroll_lines(value)
                                        {
                                            Ok(()) => format!("Wheel scroll lines: {label}"),
                                            Err(error) => format!(
                                                "Wheel scroll lines: {label} · could not save: {}",
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::Mermaid => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_markdown_mermaid();
                                    tabs[active_tab].app.status =
                                        match preferences::set_markdown_mermaid(value) {
                                            Ok(()) => {
                                                format!("Mermaid diagrams: {}", value.as_str())
                                            }
                                            Err(error) => format!(
                                                "Mermaid diagrams: {} · could not save: {}",
                                                value.as_str(),
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::CodeIndent => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_markdown_code_block_indent();
                                    tabs[active_tab].app.status =
                                        match preferences::set_markdown_code_block_indent(value) {
                                            Ok(()) => format!(
                                                "Code block indent: {:?}",
                                                preferences::markdown_code_block_indent()
                                            ),
                                            Err(error) => format!(
                                                "Code block indent: could not save: {}",
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                // `Warnings` opens its submenu in the key handler.
                                _ => {}
                            }
                        }
                        Action::SelectModel { value, speed } => {
                            let setting_tx = tabs[active_tab].setting_tx.clone();
                            select_tui_model(&mut tabs[active_tab].app, &setting_tx, &value, speed);
                        }
                        Action::PasteClipboard => {
                            let tab_id = tabs[active_tab].id;
                            request_clipboard_paste(&mut tabs[active_tab].app, tab_id, &event_tx);
                        }
                        Action::CycleThinkingLevel => {
                            let setting_tx = tabs[active_tab].setting_tx.clone();
                            cycle_tui_thinking_level(&mut tabs[active_tab].app, &setting_tx);
                        }
                        Action::ToggleProgressDetails => {
                            tabs[active_tab].app.toggle_pinned_plan();
                        }
                        Action::ToggleToolDetails => {
                            tabs[active_tab].app.toggle_all_tool_details();
                        }
                        Action::ToggleThinkingBlocks => {
                            let app = &mut tabs[active_tab].app;
                            app.show_thinking_blocks = !app.show_thinking_blocks;
                            app.toggled_thinking_runs.clear();
                            let key = app.keymap.current().display_keys(keymap::THINKING_TOGGLE);
                            app.status = if app.show_thinking_blocks {
                                format!("Thinking blocks shown · {key} to hide")
                            } else {
                                format!("Thinking blocks hidden · {key} to show")
                            };
                        }
                        Action::SetThinking(selection) => {
                            tabs[active_tab].app.thinking_picker = None;
                            let setting_tx = tabs[active_tab].setting_tx.clone();
                            let command =
                                format!("/thinking {}", thinking_selection_label(selection));
                            request_thinking_selection(
                                &mut tabs[active_tab].app,
                                &setting_tx,
                                selection,
                                &command,
                            );
                        }
                        Action::SaveThinkingLevel => {
                            let app = &mut tabs[active_tab].app;
                            app.status = thinking_save_status(app, &theme::settings_path());
                        }
                        Action::QueueSteer => {
                            let queue_tx = tabs[active_tab].queue_tx.clone();
                            queue_steer_prompt(
                                &mut tabs[active_tab].app,
                                &queue_tx,
                                matches!(mode, SessionMode::Remote(_)),
                            );
                        }
                        Action::QueueFollowUp => {
                            let queue_tx = tabs[active_tab].queue_tx.clone();
                            queue_follow_up_prompt(
                                &mut tabs[active_tab].app,
                                &queue_tx,
                                matches!(mode, SessionMode::Remote(_)),
                            );
                        }
                        Action::Dequeue => {
                            let tab = &mut tabs[active_tab];
                            match tab.dequeue_tx.send(()) {
                                Ok(()) => {
                                    tab.app.status = "Restoring queued messages…".to_owned();
                                }
                                Err(_) => {
                                    tab.app.status =
                                        "Session unavailable · queued messages were not restored"
                                            .to_owned();
                                }
                            }
                        }
                        Action::ExternalEditor => {
                            run_external_editor(&mut tabs[active_tab].app, &session);
                        }
                        Action::FocusToolDetails => {
                            tabs[active_tab].app.focus_tool_details();
                        }
                        Action::ExitToolDetailFocus => {
                            tabs[active_tab].app.exit_tool_detail_focus();
                        }
                        Action::MoveToolDetailFocus(direction) => {
                            tabs[active_tab].app.move_tool_detail_focus(direction);
                        }
                        Action::ToggleFocusedToolDetail => {
                            tabs[active_tab].app.toggle_focused_tool_detail();
                        }
                        Action::ExpandFocusedToolDetail => {
                            tabs[active_tab].app.set_focused_tool_detail_expanded(true);
                        }
                        Action::CollapseFocusedToolDetail => {
                            tabs[active_tab].app.set_focused_tool_detail_expanded(false);
                        }
                        Action::ToggleAccess => match &*mode {
                            SessionMode::Remote(remote) => {
                                let session_id = tabs[active_tab]
                                    .remote_session_id
                                    .clone()
                                    .context("remote tab has no session ID")?;
                                let panel = open_access_panel(
                                    &remote.client,
                                    remote.access.clone(),
                                    session_id,
                                )
                                .await;
                                tabs[active_tab].app.access_panel = Some(panel);
                            }
                            SessionMode::Local(_) => {
                                tabs[active_tab].app.status =
                                    "Sharing controls require --server mode".to_owned();
                            }
                        },
                        Action::Access(access_action) => match access_action {
                            AccessAction::Close => {
                                tabs[active_tab].app.access_panel = None;
                            }
                            action => match &*mode {
                                SessionMode::Remote(remote) => {
                                    if let Some(panel) = tabs[active_tab].app.access_panel.as_mut()
                                    {
                                        handle_access_action(panel, action, &remote.client).await;
                                    }
                                }
                                SessionMode::Local(_) => {}
                            },
                        },
                        Action::ApplyScopedModels(models) => match &*mode {
                            SessionMode::Local(_) => {
                                if tabs[active_tab]
                                    .setting_tx
                                    .send(SessionSettingRequest::ScopedModels(models))
                                    .is_err()
                                {
                                    tabs[active_tab].app.status =
                                        "Session unavailable · model scope was not applied"
                                            .to_owned();
                                }
                            }
                            SessionMode::Remote(_) => {
                                tabs[active_tab].app.status =
                                    "Model scope is server-side and unavailable from remote tabs"
                                        .to_owned();
                            }
                        },
                        Action::SaveScopedModels(save) => {
                            let result = match &save {
                                ScopedModelsSave::Clear => vanora_core::clear_enabled_models(),
                                ScopedModelsSave::Persist(patterns) => {
                                    vanora_core::persist_enabled_models(patterns)
                                }
                            };
                            match result {
                                Ok(()) => {
                                    if let Some(editor) =
                                        tabs[active_tab].app.scoped_models_editor.as_mut()
                                    {
                                        editor.dirty = false;
                                    }
                                    if let SessionMode::Local(local) = mode {
                                        local.settings.scoped_models =
                                            tabs[active_tab].app.scoped_models.clone();
                                    }
                                    tabs[active_tab].app.status = match &save {
                                        ScopedModelsSave::Clear => {
                                            "Model scope cleared · all authenticated models are available"
                                                .to_owned()
                                        }
                                        ScopedModelsSave::Persist(patterns) => format!(
                                            "Model scope saved · {} pattern(s)",
                                            patterns.len()
                                        ),
                                    };
                                }
                                Err(error) => {
                                    tabs[active_tab].app.status = format!(
                                        "Could not save model scope: {}",
                                        sanitize_terminal_text(&format!("{error:#}"))
                                    );
                                }
                            }
                        }
                        Action::Durable(action) => match &*mode {
                            SessionMode::Remote(remote)
                                if matches!(&remote.access, RemoteAccess::Owner) =>
                            {
                                let client = remote.client.clone();
                                match action {
                                    DurableAction::Refresh => request_durable_tasks(
                                        client,
                                        tabs[active_tab].id,
                                        event_tx.clone(),
                                    ),
                                    DurableAction::OpenDetail(task_id) => {
                                        request_durable_task_detail(
                                            client,
                                            tabs[active_tab].id,
                                            task_id,
                                            event_tx.clone(),
                                        );
                                    }
                                    DurableAction::LoadNextPage {
                                        task_id,
                                        conversation_id,
                                        after,
                                    } => request_durable_entries_page(
                                        client,
                                        tabs[active_tab].id,
                                        task_id,
                                        conversation_id,
                                        after,
                                        event_tx.clone(),
                                    ),
                                }
                            }
                            _ => {
                                tabs[active_tab].app.status =
                                    "Durable is owner/server-only · this tab cannot access it"
                                        .to_owned();
                            }
                        },
                        Action::OpenHost(_)
                        | Action::PairHost(_)
                        | Action::OpenRemote
                        | Action::HostOnLan
                        | Action::CopyLanPairingCode(_)
                        | Action::None => {}
                    }
                    if let Some((source_id, point, prompt)) =
                        tabs[active_tab].app.pending_branch.take()
                    {
                        let mode = hosts.mode(&tabs[active_tab]);
                        mode.request_branch(
                            &mut tabs[active_tab],
                            source_id,
                            point,
                            prompt,
                            &event_tx,
                        );
                    }
                }
                Event::Mouse(_)
                    if matches!(
                        tabs[active_tab].app.host_picker,
                        Some(hosts::HostPicker::ShowInvitation(_))
                    ) => {}
                Event::Mouse(mouse) => match mouse.kind {
                    MouseEventKind::Down(MouseButton::Left) => {
                        // Every press drops the previous drag; a press in the transcript starts a
                        // new one, and a press without motion keeps today's click behaviour.
                        tabs[active_tab].app.transcript_selection = None;
                        tabs[active_tab].app.transcript_autoscroll = None;
                        tabs[active_tab].app.transcript_scrollbar_drag = false;
                        tabs[active_tab].app.transcript_scrollbar_grab = 0;
                        tabs[active_tab].app.prompt_selection = None;
                        tabs[active_tab].app.card_selection = None;
                        tabs[active_tab].app.card_scrollbar_drag = None;
                        tabs[active_tab].app.card_autoscroll = None;
                        tabs[active_tab].app.band_path_selection = None;
                        // A docked picker keeps a press on its own rows: the press selected the
                        // row, or it is the picker's confirm key, which runs through the key path
                        // on the next turn so the mouse and the keyboard share one activation.
                        let picker_press = handle_picker_mouse(
                            &mut tabs[active_tab].app,
                            &last_rows.picker,
                            mouse,
                        );
                        if let PickerMouseEvent::Key(key) = &picker_press {
                            terminal_events.defer(Event::Key(*key));
                        }
                        let autocomplete_press = last_rows
                            .autocomplete
                            .iter()
                            .find(|(row, _)| *row == mouse.row)
                            .map(|(_, index)| *index);
                        if !matches!(picker_press, PickerMouseEvent::Ignored) {
                            // The picker took the press; no tab, link or selection starts from it.
                        } else if let Some(index) = autocomplete_press {
                            // A press on a candidate selects it and completes it, the way Tab
                            // does, through the key path on the next turn.
                            if let Some(menu) = &mut tabs[active_tab].app.prompt_autocomplete_menu {
                                menu.selected = index.min(menu.items.len().saturating_sub(1));
                            }
                            terminal_events
                                .defer(Event::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)));
                        } else if let Some(target) = last_rows.band_target(mouse.row, mouse.column)
                        {
                            // A segment of the status band opens what it names; see
                            // `status_band`.
                            let mode = hosts.mode_mut(&tabs[active_tab]);
                            crate::status_band::press_band_target(
                                target,
                                CommandContext {
                                    tabs: &mut tabs,
                                    active_tab,
                                    mode,
                                    event_tx: &event_tx,
                                    next_agent_setting_sync_id: &mut next_agent_setting_sync_id,
                                },
                                Instant::now(),
                            );
                            changed = true;
                        } else if last_rows.plan_rule == Some(mouse.row) {
                            // The pinned plan's rule folds or unfolds its steps, the way a card's
                            // top border expands the card.
                            tabs[active_tab].app.toggle_pinned_plan();
                            changed = true;
                        } else if last_rows
                            .side_question
                            .is_some_and(|(first, _)| first == mouse.row)
                        {
                            // The `/btw` card's rule names the key that closes it; a click on it
                            // closes it too.
                            tabs[active_tab].app.close_side_question();
                            changed = true;
                        } else if jump_to_latest_press(
                            &mut tabs[active_tab].app,
                            jump_to_latest_hit,
                            mouse,
                        ) {
                            // The label jumps back to the newest output, like pi's indicator: the
                            // press is the whole gesture, so no text selection starts from it.
                        } else if search_button_press(
                            &mut tabs[active_tab].app,
                            search_buttons,
                            mouse,
                        ) {
                            // The press stepped the search, the way the search keys do; the box's
                            // rule is a click target, so no text selection starts on it.
                        } else if mouse.row == 0
                            && last_rows
                                .history_search
                                .is_some_and(|(start, end)| (start..=end).contains(&mouse.column))
                        {
                            history_search::open(&mut tabs[active_tab], &event_tx);
                        } else if mouse.row == 0
                            && last_rows
                                .new_tab
                                .is_some_and(|(start, end)| (start..=end).contains(&mouse.column))
                        {
                            // The tab strip's `+` opens a new session, the way the new-tab key
                            // does, on the active tab's host.
                            let mode = hosts.mode(&tabs[active_tab]);
                            open_new_tab(
                                &mut tabs,
                                &mut active_tab,
                                mode,
                                &event_tx,
                                &mut next_tab_id,
                            )
                            .await;
                        } else if mouse.row == 0
                            && let Some((index, close)) = tab_hits
                                .iter()
                                .find(|hit| mouse.column >= hit.start && mouse.column <= hit.end)
                                .map(|hit| {
                                    (
                                        hit.index,
                                        mouse.column >= hit.close_start
                                            && mouse.column <= hit.close_end,
                                    )
                                })
                        {
                            if close {
                                let mode = hosts.mode(&tabs[index]);
                                if close_tab_at(
                                    index,
                                    &mut tabs,
                                    &mut active_tab,
                                    mode,
                                    &event_tx,
                                    &mut event_rx,
                                    &mut deferred_events,
                                    &mut next_tab_id,
                                )
                                .await?
                                {
                                    break 'session;
                                }
                            } else {
                                active_tab = index;
                                reset_double_key_timers(&mut tabs[active_tab].app);
                            }
                        } else if let Some(hit) = hit_at(hyperlink_hits, mouse.row, mouse.column) {
                            // A link opens instead of starting a drag; a non-openable scheme is
                            // ignored, and a failed opener reports why in the status row.
                            if let Err(error) = open_url(&hit.url) {
                                tabs[active_tab].app.status = error;
                            }
                        } else if let Some(editor) = last_rows.editor_input
                            && editor.contains(mouse)
                        {
                            // A press on the prompt input places the cursor at its cell and starts
                            // the screen selection a drag extends.
                            tabs[active_tab].app.begin_prompt_selection(editor, mouse);
                        } else {
                            // Presses on a card: the scrollbar of an open viewport takes the thumb
                            // (a press on its track jumps the thumb there first), the viewport's
                            // text starts a selection held in the card body's own rows, and the
                            // body of a collapsed card that hides content opens it into a
                            // viewport. Each gives the card the focus; a press anywhere else takes
                            // it away and leaves the viewport open. A card's top border still
                            // expands it on release.
                            let app = &mut tabs[active_tab].app;
                            let card = last_rows
                                .tool_cards
                                .iter()
                                .find(|hit| hit.contains(mouse.row))
                                .copied();
                            let viewport = card
                                .and_then(|hit| hit.viewport.map(|viewport| (hit.id, viewport)));
                            let mut card_took_press = true;
                            if let Some((id, viewport)) = viewport
                                && viewport.on_scrollbar(mouse.row, mouse.column)
                            {
                                app.focus_card_viewport(id);
                                let window_row = viewport.window_row(mouse.row) as usize;
                                let (thumb_start, thumb_rows) = viewport.geometry.thumb();
                                let grab = if (thumb_start..thumb_start + thumb_rows)
                                    .contains(&window_row)
                                {
                                    window_row - thumb_start
                                } else {
                                    let grab = thumb_rows / 2;
                                    app.set_card_viewport_start(
                                        id,
                                        viewport
                                            .geometry
                                            .start_for_thumb(window_row.saturating_sub(grab)),
                                    );
                                    grab
                                };
                                app.card_scrollbar_drag = Some((id, grab));
                                changed = true;
                            } else if let Some((id, viewport)) = viewport
                                && viewport.in_body(mouse.row)
                            {
                                app.focus_card_viewport(id);
                                let start = app
                                    .card_viewport_start(id)
                                    .unwrap_or(viewport.geometry.start);
                                let cell = (
                                    start + viewport.window_row(mouse.row) as usize,
                                    viewport.text_column_at(mouse.column),
                                );
                                app.card_selection = Some(CardSelection {
                                    id,
                                    anchor: cell,
                                    cursor: cell,
                                    dragged: false,
                                });
                                changed = true;
                            } else if let Some(hit) = card
                                && hit.scrollable
                                && hit.viewport.is_none()
                                && hit.title_row != Some(mouse.row)
                            {
                                // Opening the viewport moves the card's rows, so this press
                                // starts no selection.
                                if app.focus_card_viewport(hit.id) {
                                    changed = true;
                                }
                            } else {
                                card_took_press = false;
                                let keeps_focus = card
                                    .is_some_and(|hit| app.transcript.focused_card == Some(hit.id));
                                if !keeps_focus && app.blur_card() {
                                    changed = true;
                                }
                            }
                            if card_took_press {
                                // The card handled the press; no transcript selection starts.
                            } else {
                                match transcript_press(transcript_rows, mouse) {
                                    TranscriptPress::Scrollbar => {
                                        // The press grabbed the track: a drag scrolls the window from
                                        // the grip it started with, and no text selection starts
                                        // from the scrollbar column.
                                        tabs[active_tab].app.mark_transcript_scroll(Instant::now());
                                        if begin_transcript_scrollbar_drag(
                                            &mut tabs[active_tab].app,
                                            transcript_rows,
                                            mouse,
                                        ) {
                                            changed = true;
                                        }
                                    }
                                    TranscriptPress::Selection(cell) => {
                                        let selection = transcript_press_selection(
                                            &mut tabs[active_tab].app,
                                            transcript_rows,
                                            cell,
                                            Instant::now(),
                                        );
                                        tabs[active_tab].app.transcript_selection = Some(selection);
                                    }
                                    TranscriptPress::Nothing => {}
                                }
                            }
                        }
                    }
                    MouseEventKind::Drag(MouseButton::Left) => {
                        // A drag on a card's scrollbar moves its thumb, and a drag that started
                        // in a card's text extends that selection, scrolling the card while the
                        // pointer is past its edge; neither reaches the transcript.
                        if card_mouse_drag(&mut tabs[active_tab].app, mouse, Instant::now()) {
                            changed = true;
                        }
                        // A held track stays visible while the pointer holds it, even when the
                        // drag repeats the row it already reached.
                        if tabs[active_tab].app.transcript_scrollbar_drag {
                            tabs[active_tab].app.mark_transcript_scroll(Instant::now());
                        }
                        // The repeat check above keeps a drag that paints nothing from
                        // repainting; this marks the frame the drag does change.
                        if apply_transcript_mouse_drag(
                            &mut tabs[active_tab].app,
                            transcript_rows,
                            mouse,
                        ) {
                            changed = true;
                        }
                        // A drag that started in the prompt extends its screen selection over the
                        // input rows; the pointer may leave them and still maps to the nearest
                        // edge.
                        if let Some(editor) = last_rows.editor_input
                            && tabs[active_tab]
                                .app
                                .apply_prompt_selection_drag(editor, mouse)
                        {
                            changed = true;
                        }
                        update_transcript_autoscroll(
                            &mut tabs[active_tab].app,
                            transcript_rows,
                            mouse,
                            Instant::now(),
                        );
                    }
                    MouseEventKind::Up(MouseButton::Left) => {
                        let released_at = Instant::now();
                        let app = &mut tabs[active_tab].app;
                        // The release ends a scrollbar drag and leaves the selection to the copy
                        // and click-to-toggle handling below. The track lingers for the hide delay
                        // after the drag, the way pi keeps it for a second after a scroll.
                        if app.transcript_scrollbar_drag {
                            app.mark_transcript_scroll(released_at);
                        }
                        app.transcript_scrollbar_drag = false;
                        app.transcript_scrollbar_grab = 0;
                        // With copy on select, the selection a drag made is copied once it settles
                        // (see `SELECTION_COPY_SETTLE`), and stays highlighted. The explicit
                        // behavior leaves it for a right click or the copy key.
                        let card_copy =
                            apply_card_release(app).map(|text| (text, "Copying card selection…"));
                        let transcript_copy = apply_transcript_release(
                            app,
                            transcript_rows,
                            tool_detail_rows,
                            thinking_run_rows,
                            summary_card_rows,
                        )
                        .map(|text| (text, "Copying transcript selection…"));
                        let prompt_copy = app
                            .apply_prompt_selection_release()
                            .map(|text| (text, "Copying prompt selection…"));
                        if let Some((text, status)) = card_copy.or(transcript_copy).or(prompt_copy)
                        {
                            schedule_selection_copy(app, text, status, released_at);
                        }
                    }
                    MouseEventKind::Down(MouseButton::Right) => {
                        // With a mouse selection on screen the press copies it, the way a terminal
                        // copies its own selection on a right click, and clears its highlight.
                        // Without one it pastes, like Ctrl+V; the paste changes the prompt, so a
                        // prompt screen selection cannot outlive it.
                        let tab_id = tabs[active_tab].id;
                        let selected = match selection_copy_action(&tabs[active_tab].app) {
                            Some(Action::CopyPromptSelection) => tabs[active_tab]
                                .app
                                .selected_prompt_text()
                                .map(|text| (text, "Copying prompt selection…")),
                            Some(Action::CopyCardSelection) => tabs[active_tab]
                                .app
                                .selected_card_text()
                                .map(|text| (text, "Copying card selection…")),
                            Some(Action::CopyPathSelection) => tabs[active_tab]
                                .app
                                .band_path_selection
                                .clone()
                                .map(|path| (path, "Copying path…")),
                            Some(_) => tabs[active_tab]
                                .app
                                .transcript_selection
                                .and_then(|selection| transcript_rows.selected_text(&selection))
                                .map(|text| (text, "Copying transcript selection…")),
                            None => None,
                        }
                        .filter(|(text, _)| !text.trim().is_empty());
                        if let Some((text, status)) = selected {
                            // The explicit copy supersedes a copy still waiting to settle.
                            tabs[active_tab].app.pending_selection_copy = None;
                            tabs[active_tab].app.status = status.to_owned();
                            spawn_clipboard_copy(
                                &event_tx,
                                tab_id,
                                text,
                                false,
                                ClipboardCopySource::TranscriptSelection,
                            );
                            tabs[active_tab].app.transcript_selection = None;
                            tabs[active_tab].app.prompt_selection = None;
                            tabs[active_tab].app.card_selection = None;
                            tabs[active_tab].app.band_path_selection = None;
                        } else {
                            tabs[active_tab].app.prompt_selection = None;
                            request_clipboard_paste(&mut tabs[active_tab].app, tab_id, &event_tx);
                        }
                    }
                    MouseEventKind::Moved => {
                        // A bare pointer move follows the hover cell only: it starts no selection
                        // or click and leaves the scroll offset alone. The scrollbar and the search
                        // box's navigation buttons read that cell for their hover.
                        set_pointer(
                            &mut tabs[active_tab].app,
                            transcript_rows,
                            Some((mouse.column, mouse.row)),
                        );
                    }
                    MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                        // Scrolling changes the text under the highlight, so a prompt screen
                        // selection ends with the frame that painted it.
                        tabs[active_tab].app.prompt_selection = None;
                        let direction: i8 = if mouse.kind == MouseEventKind::ScrollUp {
                            -1
                        } else {
                            1
                        };
                        // The wheel over the focused card scrolls inside it.
                        let over_card = tabs[active_tab]
                            .app
                            .transcript
                            .focused_card
                            .and_then(|id| last_rows.tool_cards.iter().find(|hit| hit.id == id))
                            .is_some_and(|hit| hit.contains(mouse.row));
                        // The wheel over the autocomplete menu walks its candidates.
                        let over_autocomplete = last_rows
                            .autocomplete
                            .first()
                            .zip(last_rows.autocomplete.last())
                            .is_some_and(|((first, _), (last, _))| {
                                mouse.row >= *first && mouse.row <= last.saturating_add(1)
                            });
                        // The wheel over the `/btw` card scrolls its answer, three rows a notch.
                        let over_side_question = last_rows
                            .side_question
                            .is_some_and(|(first, last)| (first..=last).contains(&mouse.row));
                        if over_card {
                            if tabs[active_tab].app.scroll_card_viewport(direction) {
                                changed = true;
                            }
                        } else if over_side_question {
                            if tabs[active_tab]
                                .app
                                .scroll_side_question(isize::from(direction) * 3)
                            {
                                changed = true;
                            }
                        } else if over_autocomplete {
                            if let Some(menu) = &mut tabs[active_tab].app.prompt_autocomplete_menu {
                                let last = menu.items.len().saturating_sub(1);
                                menu.selected = if direction < 0 {
                                    menu.selected.saturating_sub(1)
                                } else {
                                    (menu.selected + 1).min(last)
                                };
                                changed = true;
                            }
                        } else {
                            match handle_picker_mouse(
                                &mut tabs[active_tab].app,
                                &last_rows.picker,
                                mouse,
                            ) {
                                // The wheel over a picker panel moves its selection one row, through
                                // the selection key the picker already answers.
                                PickerMouseEvent::Key(key) => {
                                    terminal_events.defer(Event::Key(key));
                                }
                                PickerMouseEvent::Handled => {}
                                PickerMouseEvent::Ignored => {
                                    let app = &mut tabs[active_tab].app;
                                    app.scroll_with_wheel(
                                        direction,
                                        mouse.modifiers.contains(KeyModifiers::ALT),
                                    );
                                }
                            }
                        }
                    }
                    _ => {}
                },
                Event::Paste(text) => {
                    if hosts::handle_picker_paste(&mut tabs[active_tab].app, &text) {
                        continue;
                    }
                    tabs[active_tab].app.prompt_selection = None;
                    let inserted_prompt = route_bracketed_paste(&mut tabs[active_tab].app, &text);
                    if inserted_prompt {
                        let tab_id = tabs[active_tab].id;
                        let autocomplete_root = tabs[active_tab].autocomplete_root.clone();
                        schedule_prompt_autocomplete(
                            &mut tabs[active_tab].app,
                            tab_id,
                            autocomplete_root,
                            &event_tx,
                            false,
                        );
                    }
                }
                _ => {}
            }
        }

        let flash_now = Instant::now();
        // A drag held past the transcript edge scrolls one row per interval; the loop's existing
        // 50 ms idle tick is the timer, so no busy loop is needed.
        if advance_transcript_autoscroll(
            &mut tabs[active_tab].app,
            &last_rows.transcript,
            last_rows.document_rows,
            flash_now,
        ) {
            changed = true;
        }
        // A selection drag held past a card viewport's edge scrolls the card the same way.
        if advance_card_autoscroll(&mut tabs[active_tab].app, flash_now) {
            changed = true;
        }
        for tab in &mut tabs {
            if tab.app.expire_flash(flash_now) {
                changed = true;
            }
            // A copy-on-select copy whose selection settled goes to the clipboard now.
            if let Some(copy) = take_due_selection_copy(&mut tab.app, flash_now) {
                tab.app.status = copy.status.to_owned();
                spawn_clipboard_copy(
                    &event_tx,
                    tab.id,
                    copy.text,
                    false,
                    ClipboardCopySource::TranscriptSelection,
                );
                changed = true;
            }
        }
        let scroll = (
            tabs[active_tab].app.scroll_from_bottom,
            tabs[active_tab].app.todos_scroll_from_bottom,
            tabs[active_tab].app.goal_scroll_from_bottom,
            tabs[active_tab].app.info_page_scroll_from_bottom,
        );
        if scroll != painted_scroll {
            painted_scroll = scroll;
            tabs[active_tab].app.mark_transcript_scroll(Instant::now());
            changed = true;
        }
        if tabs[active_tab]
            .app
            .expire_transcript_scroll_activity(Instant::now())
        {
            changed = true;
        }
        if resize_hold_until.is_some_and(|until| Instant::now() >= until) {
            // The size stopped changing: lay the transcript out at the size the resize ended on.
            resize_hold_until = None;
            changed = true;
        }
        if changed {
            dirty = true;
        }
        if terminal_io.generation() != seen_generation {
            // The terminal was left and re-entered (suspend, external editor), which
            // always follows a terminal event, so the frame is already due. No pointer report
            // arrives while the terminal is gone, so the hover ends with the old generation.
            set_pointer(&mut tabs[active_tab].app, &last_rows.transcript, None);
            dirty = true;
        }
        if dirty && clock.is_due(Instant::now()) {
            tabs[active_tab]
                .app
                .transcript
                .hold_layout_width(resize_hold_until.is_some());
            let generation = terminal_io.generation();
            if generation != seen_generation {
                seen_generation = generation;
                (width, height) = terminal::size().context("read terminal size")?;
                terminal_io.set_clear_on_shrink(preferences::current().clear_on_shrink);
                image_painter.forget();
            }
            let app = &tabs[active_tab].app;
            if let Some(frame_rows) = terminal.draw(
                &terminal_io,
                (width, height),
                |reporter| {
                    let mut sequences =
                        reporter.update(app.program_status(), app.session_name.as_deref());
                    sequences.extend(reporter.update_progress(
                        app.terminal_progress_active(),
                        app.show_terminal_progress,
                    ));
                    sequences
                },
                |frame| {
                    let mut rows = draw(app, &tabs, active_tab, frame, image_protocol);
                    if app.history_search.is_none() && tui_plugins::is_open(app) {
                        tui_plugins::draw(app, frame);
                        rows.images.clear();
                    }
                    rows
                },
                |rows| image_painter.frame(&rows.images),
            )? {
                last_rows = frame_rows;
                // The frame dropped a selection whose overlay took the rows away.
                if last_rows.selection_expired {
                    tabs[active_tab].app.transcript_selection = None;
                    tabs[active_tab].app.transcript_autoscroll = None;
                }
                let mut frame_feedback_changed = false;
                // Remember the frame's geometry so input scrolls from the position it painted.
                if tabs[active_tab].app.history_search.is_none()
                    && !matches!(
                        tabs[active_tab].app.host_picker,
                        Some(hosts::HostPicker::ShowInvitation(_))
                    )
                {
                    let app = &mut tabs[active_tab].app;
                    app.record_transcript_geometry(last_rows.document_rows, last_rows.painted_rows);
                    // A reveal of the focused tool card, or a card toggled in place, moved the
                    // window once; the offset it settled on becomes the reader's, so the next
                    // scroll starts from there.
                    if let Some(offset) = last_rows.revealed_scroll.take() {
                        let top = last_rows
                            .document_rows
                            .saturating_sub(last_rows.painted_rows);
                        app.scroll_from_bottom = offset.min(top);
                        app.reveal_focused_tool_detail = false;
                        app.freeze_while_away_from_bottom();
                    }
                    app.card_anchor = None;
                    app.last_tool_cards = last_rows.tool_cards.clone();
                    // The offset can grow when output arrives below a frozen window, and a reveal
                    // or a card toggled in place moves it with the frame. Neither is a scroll by
                    // the reader, so neither activates the scrollbar.
                    painted_scroll.0 = app.scroll_from_bottom;
                    // Replacing the rows truncates them when the document got shorter, so a
                    // search never matches a row the last frame no longer drew. A frame that
                    // reused the last extraction leaves the rows it reported in place.
                    if let Some(text) = last_rows.transcript_text.take() {
                        app.last_transcript_text = text;
                    }
                    if app.search.is_some() && app.search_pending_refresh {
                        app.search_pending_refresh = false;
                        input::refresh_transcript_search(app);
                        frame_feedback_changed = true;
                    } else if input::refresh_transcript_search_document(app) {
                        frame_feedback_changed = true;
                    }
                    if std::mem::take(&mut app.debug_log_pending) {
                        finish_tui_debug_log(app, width, height);
                        frame_feedback_changed = true;
                    }
                    if app.search.is_none() {
                        app.last_transcript_text = TranscriptText::default();
                    }
                    app.last_user_prompt_rows = std::mem::take(&mut last_rows.user_prompt_rows);
                    app.last_hyperlink_hits = std::mem::take(&mut last_rows.hyperlinks);
                }
                clock.mark(Instant::now());
                dirty = frame_feedback_changed;
            } else {
                dirty = false;
            }
        }
        // Terminal input wakes the loop through its own channel, so an idle loop sleeps until the
        // next thing that changes the screen: a frame deadline, a spinner tick, or an input event.
        let wake_at = if dirty {
            clock.deadline(Instant::now())
        } else if tabs[active_tab].app.transcript_autoscroll.is_some()
            || tabs[active_tab].app.card_autoscroll.is_some()
        {
            // A drag held still past an edge sends no events, so the tick has to keep scrolling
            // it; sleeping the idle wait would stall the scroll until the pointer moves again.
            Instant::now() + TICK
        } else if widgets::tab_strip::frame_is_animated(
            &tabs,
            active_tab,
            usize::from(width.max(1)),
        ) {
            Instant::now() + TICK
        } else {
            Instant::now() + IDLE_WAIT
        };
        // A held layout is laid out again once the resize settles, even when nothing else wakes
        // the loop.
        let wake_at = resize_hold_until.map_or(wake_at, |until| wake_at.min(until));
        // A copy-on-select copy goes out when its selection settles, even on an idle loop.
        let wake_at = tabs
            .iter()
            .filter_map(|tab| tab.app.pending_selection_copy.as_ref())
            .map(|copy| copy.due)
            .fold(wake_at, Instant::min);
        // The mascot moves only while the welcome rows are on screen, and the loop wakes just for
        // its next pose rather than ticking.
        let mascot_due =
            widgets::mascot::on_screen(&tabs[active_tab].app, usize::from(width.max(1)))
                .then(|| widgets::mascot::next_pose_at(&tabs[active_tab].app, Instant::now()));
        let wake_at = mascot_due.map_or(wake_at, |due| wake_at.min(due));

        tokio::select! {
            _ = time::sleep_until(wake_at.into()) => {
                // The frame deadline can wake the loop every 16 ms during an input
                // burst, so the spinner keeps its own 50 ms cadence.
                let now = Instant::now();
                if mascot_due.is_some_and(|due| now >= due) {
                    dirty = true;
                }
                if now.saturating_duration_since(last_animation) >= TICK
                    && widgets::tab_strip::frame_is_animated(&tabs, active_tab, usize::from(width.max(1)))
                {
                    last_animation = now;
                    tabs[active_tab].app.spinner_frame =
                        tabs[active_tab].app.spinner_frame.wrapping_add(1);
                    dirty = true;
                }
            }
            Some(()) = terminal_events.notified() => {}
            // A batch that filled up left events queued; take the next batch now
            // instead of sleeping on a channel that is already ready.
            () = std::future::ready(()), if more_worker_events => {}
            event = event_rx.recv() => {
                if let Some((tab_id, event)) = event {
                    if let UiEvent::TabResumed { result, .. } = event {
                        place_loaded_resume(
                            &mut tabs,
                            &mut active_tab,
                            &mut next_tab_id,
                            hosts.primary(),
                            &event_tx,
                            tab_id,
                            *result,
                        );
                    } else if let UiEvent::RemoteTabReady { result } = event {
                        place_remote_tab(&mut tabs, &mut active_tab, tab_id, *result, &event_tx);
                    } else if let UiEvent::LanPairingFinished { result } = event {
                        hosts.finish_pair(tab_id, result, &mut tabs, &mut next_tab_id, &event_tx);
                    } else if let UiEvent::HostTabOpened { name, result } = event {
                        hosts.finish_open(name, tab_id, *result, &mut tabs, &mut active_tab, &event_tx);
                    } else if let UiEvent::BranchedTabReady { result, prompt, .. } = event {
                        place_branched_tab(
                            &mut tabs,
                            &mut active_tab,
                            &mut next_tab_id,
                            hosts.primary(),
                            &event_tx,
                            tab_id,
                            *result,
                            prompt,
                        );
                    } else {
                        dispatch_worker_event_with_notification(
                            &mut tabs,
                            tab_id,
                            event,
                            !terminal_io.is_terminal_focused(),
                            &event_tx,
                        );
                    }
                    dirty = true;
                }
            }
        }
    }

    // Restore the user's terminal before waiting for background workers to
    // settle; graceful shutdown may take longer than a single event-loop tick.
    termination_listener.abort();
    // The cached size is the width the last frame was painted at, so the output that follows the
    // closed TUI does not probe the terminal again.
    let exit_width = width;
    drop(terminal_events);
    drop(terminal);
    drop(session);
    // The alternate screen is gone now, so the transcript or resume hint lands in
    // the terminal's main screen and scrollback.
    if let Some(tab) = tabs.get(active_tab) {
        let session_id = tab.session_id.map(|id| id.to_string());
        if tui_mode == preferences::TuiMode::Fullscreen {
            print_fullscreen_exit_output(&tab.app, session_id.as_deref(), exit_width);
            // The transcript option prints history; pi's resume line follows it. The banner and
            // the resume-hint option already carry the resume command.
            if preferences::current().fullscreen_exit_output
                == preferences::FullscreenExitOutput::Transcript
            {
                print_resume_hint(session_id.as_deref());
            }
        } else {
            print_resume_hint(session_id.as_deref());
        }
    }
    for tab in tabs {
        shutdown_tab(tab, &mut event_rx, &mut deferred_events).await;
    }
    // The screen is restored and every tab had its grace window, so leave now instead of dropping
    // the runtime: a sandboxed `!` command runs in a blocking task the runtime cannot cancel, and
    // dropping it would keep the process alive until that command finishes.
    std::process::exit(0);
}
