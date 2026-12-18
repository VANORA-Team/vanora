//! Vanora text-to-image generation and publication of a new PNG file.

use std::{io::Cursor, path::Path};

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use image::{ImageFormat, ImageReader, Limits};
use serde::Deserialize;
use serde_json::json;

use super::{AuthorizedCall, ToolResult, ensure_write_target_not_protected};
use crate::runtime::{
    CancellationToken, ModelConfig, ProviderUsage, ProviderUsageCost, SubagentConfig,
    ToolWorkspace,
    images::{
        ImagesContext, ImagesInputContent, ImagesModel, ImagesOptions, ImagesOutputContent,
        generate_images,
    },
    provider::{VANORA_PROVIDER_ID, resolve_provider_auth, vanora_image_models},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    prompt: String,
    path: String,
    model: Option<String>,
    size: Option<String>,
    quality: Option<String>,
}

async fn resolve_model(
    config: &SubagentConfig,
    requested: Option<&str>,
) -> Result<(ImagesModel, String)> {
    // The session's generic credential belongs only to the active provider.
    let active = config.provider.id() == VANORA_PROVIDER_ID;
    let (kind, key) = if active {
        let key = config
            .api_key_override
            .clone()
            .or_else(|| (!config.api_key.is_empty()).then(|| config.api_key.clone()));
        (config.provider.clone(), key)
    } else {
        let kind = ModelConfig::load_default_shared()?
            .provider_kind(VANORA_PROVIDER_ID)?
            .context("Vanora API is unavailable")?;
        let key = config
            .provider_overrides
            .get(VANORA_PROVIDER_ID)
            .and_then(|overrides| overrides.api_key.clone());
        (kind, key)
    };
    let auth = resolve_provider_auth(kind, key, None, active).await?;
    ensure!(
        auth.configured,
        "Sign in with /login vanora or set VANORA_DEV_API_KEY to generate images"
    );
    let models = vanora_image_models(Some(&auth.api_key));
    let model = select_image_model(&models, requested)
        .with_context(|| "This account has no available image model")?;
    Ok((model.clone(), auth.api_key))
}

/// Select the image model for one call. A requested id, like the catalog it
/// comes from, is external data: one that is no longer listed falls back to
/// the first available model instead of failing the call.
fn select_image_model<'a>(
    models: &'a [ImagesModel],
    requested: Option<&str>,
) -> Option<&'a ImagesModel> {
    requested
        .and_then(|id| models.iter().find(|model| model.id == id))
        .or_else(|| models.first())
}

pub(super) async fn run(
    authorized: &AuthorizedCall,
    root: &Path,
    workspace: &ToolWorkspace,
    config: &SubagentConfig,
    cancellation: &CancellationToken,
) -> Result<ToolResult> {
    let request = Request::deserialize(&authorized.call().input)?;
    let model = resolve_model(config, request.model.as_deref());
    request
        .generate(authorized, root, workspace, model, cancellation)
        .await
}

impl Request {
    async fn generate(
        &self,
        authorized: &AuthorizedCall,
        root: &Path,
        workspace: &ToolWorkspace,
        model: impl Future<Output = Result<(ImagesModel, String)>>,
        cancellation: &CancellationToken,
    ) -> Result<ToolResult> {
        ensure!(
            !self.prompt.trim().is_empty(),
            "Specify a non-empty image prompt"
        );
        ensure!(
            Path::new(&self.path)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("png")),
            "Specify a new .png path"
        );
        let path = workspace
            .file_system
            .resolve_for_write(&workspace.root, &self.path)
            .await?;
        ensure_write_target_not_protected(
            &path,
            root,
            &authorized.additional_workspace_roots,
            authorized.host_task_checkout.as_deref(),
            authorized.boundary,
        )?;
        let local = workspace
            .file_system
            .local_path(&path)
            .context("Image generation requires a local workspace")?;
        let approval = &authorized.approval_lifetime;
        let _guard = tokio::select! {
            biased;
            _ = cancellation.cancelled() => bail!("Operation aborted"),
            _ = approval.cancelled() => bail!("Permission settings changed"),
            guard = workspace.lock_path(&path) => guard,
        };
        ensure!(
            !tokio::fs::try_exists(&local).await?,
            "Image destination already exists: {}",
            self.path
        );
        let generate = async {
            let (model, key) = model.await?;
            let context = ImagesContext {
                input: vec![ImagesInputContent::Text {
                    text: self.prompt.clone(),
                }],
            };
            let options = ImagesOptions {
                api_key: Some(key),
                size: self.size.clone(),
                quality: self.quality.clone(),
                cancellation: Some(cancellation.clone()),
                ..Default::default()
            };
            Ok::<_, anyhow::Error>(generate_images(&model, &context, &options).await)
        };
        let response = tokio::select! {
            biased;
            _ = cancellation.cancelled() => bail!("Operation aborted"),
            _ = approval.cancelled() => bail!("Permission settings changed"),
            result = generate => result?,
        };
        let save = async {
            if let Some(error) = response.error_message {
                bail!("Vanora image generation failed: {error}");
            }
            let Some(ImagesOutputContent::Image { data, .. }) = response.output.into_iter().next()
            else {
                bail!("Vanora returned no image");
            };
            // Validate the entire PNG before publishing. The gateway may choose dimensions
            // different from those requested, so report the actual decoded dimensions.
            let (bytes, width, height) = tokio::task::spawn_blocking(move || -> Result<_> {
                let bytes = STANDARD.decode(data).context("Invalid image base64")?;
                let mut reader = ImageReader::with_format(Cursor::new(&bytes), ImageFormat::Png);
                let mut limits = Limits::default();
                limits.max_alloc = Some(256 * 1024 * 1024);
                reader.limits(limits);
                let image = reader.decode().context("Invalid PNG from Vanora")?;
                Ok((bytes, image.width(), image.height()))
            })
            .await??;
            workspace
                .file_system
                .create_private(&workspace.root, &path, bytes, &[cancellation, approval])
                .await?;
            let mut result = ToolResult::text(
                format!(
                    "Saved {} ({width}x{height} PNG, {})",
                    self.path, response.model
                ),
                false,
            );
            result.details = Some(
                json!({"path":self.path,"width":width,"height":height,"model":response.model}),
            );
            Ok::<_, anyhow::Error>(result)
        };
        // A billed response can still fail during decoding or local publication.
        let mut result = save
            .await
            .unwrap_or_else(|error| super::error_result(format!("tool error: {error:#}")));
        result.usage = response.usage.map(|usage| ProviderUsage {
            input_tokens: usage.input,
            output_tokens: usage.output,
            total_tokens: usage.total_tokens,
            cache_read_tokens: usage.cache_read,
            cache_write_tokens: usage.cache_write,
            reasoning_tokens: usage.reasoning,
            cost: Some(ProviderUsageCost {
                input: usage.cost.input,
                output: usage.cost.output,
                total: usage.cost.total,
                cache_read: usage.cost.cache_read,
                cache_write: usage.cost.cache_write,
                total_from_provider: Some(usage.cost.total_from_provider),
            }),
            ..Default::default()
        });
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{
        images::{ImageModality, ImagesInputModality, OPENAI_IMAGES_API},
        model::ToolCall,
        permissions::{PermissionPreset, PermissionRules, SessionPermissions},
        tools::authorize_without_wait,
    };

    fn image_model(id: &str) -> ImagesModel {
        ImagesModel {
            provider: "vanora".into(),
            api: OPENAI_IMAGES_API.into(),
            id: id.into(),
            name: id.into(),
            base_url: "https://vanora.dev/v1".into(),
            input: vec![ImagesInputModality::Text],
            output: vec![ImageModality::Image],
            headers: Default::default(),
            cost: Default::default(),
        }
    }

    #[test]
    fn image_model_selection_falls_back_to_the_available_catalog() {
        let models = vec![image_model("current-image"), image_model("other-image")];
        // The requested id is external data: one that is no longer listed
        // falls back to the available model, as does an omitted choice.
        assert_eq!(
            select_image_model(&models, Some("current-image"))
                .expect("listed model")
                .id,
            "current-image"
        );
        assert_eq!(
            select_image_model(&models, Some("removed-image"))
                .expect("stale model falls back")
                .id,
            "current-image"
        );
        assert_eq!(
            select_image_model(&models, None)
                .expect("omitted model uses the available one")
                .id,
            "current-image"
        );
        assert!(select_image_model(&[], None).is_none());
    }

    #[tokio::test]
    async fn image_generate_saves_the_original_png_once_and_reports_actual_dimensions() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let workspace = ToolWorkspace::local(root)?;
        let call = ToolCall {
            id: "cover".into(),
            name: "image_generate".into(),
            input: json!({"prompt":"a lake", "size":"1536x1024", "path":"assets/cover.png"}),
            arguments_error: None,
        };
        let permissions = SessionPermissions::new(
            PermissionPreset::FullAccess,
            PermissionRules::empty(),
            false,
        );
        let authorized =
            authorize_without_wait(&call, root, &permissions, &Default::default())?.unwrap();
        let request = Request::deserialize(&call.input)?;
        let mut png = Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(3, 2).write_to(&mut png, ImageFormat::Png)?;
        let png = png.into_inner();
        let reply =
            json!({"data":[{"b64_json":STANDARD.encode(&png)}], "usage":{"output_tokens":17}});
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let model = ImagesModel {
            provider: "vanora".into(),
            api: OPENAI_IMAGES_API.into(),
            id: "fixture".into(),
            name: "fixture".into(),
            base_url: format!("http://{}/v1", listener.local_addr()?),
            input: vec![ImagesInputModality::Text],
            output: vec![ImageModality::Image],
            headers: Default::default(),
            cost: Default::default(),
        };
        let app = axum::Router::new().route(
            "/v1/images/generations",
            axum::routing::post(async move || axum::Json(reply)),
        );
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = stopped.await;
                })
                .await
        });
        let cancellation = CancellationToken::new();
        let result = request
            .generate(
                &authorized,
                root,
                &workspace,
                async { Ok((model, "fixture".into())) },
                &cancellation,
            )
            .await;
        let _ = stop.send(());
        server.await??;
        let result = result?;
        assert!(!result.is_error, "{}", result.content);
        let details = result.details.unwrap();
        assert_eq!(
            (&details["width"], &details["height"]),
            (&json!(3), &json!(2))
        );
        assert_eq!(result.usage.unwrap().output_tokens, 17);
        let existing = request
            .generate(
                &authorized,
                root,
                &workspace,
                async { panic!("existing files must fail before contacting the provider") },
                &cancellation,
            )
            .await;
        assert!(existing.is_err());
        assert_eq!(std::fs::read(root.join("assets/cover.png"))?, png);
        Ok(())
    }
}
