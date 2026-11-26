//! Managed Chromium and Firefox browser sessions.

mod chromium;
mod firefox;
mod profile;

use std::io::Cursor;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use image::{ImageFormat, ImageReader};
use vanora_protocol::browser::{
    Delivery, Engine, ErrorCode, Failure, LaunchOptions, Reply, Request, Screenshot, Tab,
};

/// One browser process tree and its private profile.
pub struct Browser {
    backend: Option<Backend>,
}

enum Backend {
    Chromium(Box<chromium::Chromium>),
    Firefox(Box<firefox::Firefox>),
}

impl Browser {
    pub async fn launch(options: LaunchOptions) -> Result<Self, Failure> {
        let backend = match options.engine {
            Engine::Chromium => {
                Backend::Chromium(Box::new(chromium::Chromium::launch(&options).await?))
            }
            Engine::Firefox => {
                Backend::Firefox(Box::new(firefox::Firefox::launch(&options).await?))
            }
        };
        Ok(Self {
            backend: Some(backend),
        })
    }

    pub async fn execute(&mut self, request: Request) -> Result<Reply, Failure> {
        validate(&request)?;
        let result = match self.backend.as_mut() {
            Some(Backend::Chromium(browser)) => browser.execute(request).await,
            Some(Backend::Firefox(browser)) => browser.execute(request).await,
            None => Err(Failure::new(
                ErrorCode::NotRunning,
                "Start a browser with /browser start.",
            )),
        };

        if result.as_ref().is_err_and(|failure| {
            failure.delivery == Delivery::Unknown
                || matches!(
                    failure.code,
                    ErrorCode::Disconnected | ErrorCode::TimedOut | ErrorCode::ProtocolError
                )
        }) {
            // Retiring the process releases any input state left by a lost acknowledgement.
            let _ = self.stop().await;
        }
        result
    }

    pub async fn stop(&mut self) -> Result<(), Failure> {
        match self.backend.take() {
            Some(Backend::Chromium(mut browser)) => browser.stop().await,
            Some(Backend::Firefox(mut browser)) => browser.stop().await,
            None => Ok(()),
        }
    }

    pub fn is_running(&mut self) -> bool {
        match self.backend.as_mut() {
            Some(Backend::Chromium(browser)) => browser.is_running(),
            Some(Backend::Firefox(browser)) => browser.is_running(),
            None => false,
        }
    }

    pub fn version(&self) -> &str {
        match self.backend.as_ref() {
            Some(Backend::Chromium(browser)) => browser.version(),
            Some(Backend::Firefox(browser)) => browser.version(),
            None => "",
        }
    }
}

fn validate(request: &Request) -> Result<(), Failure> {
    match request {
        Request::Open { url } | Request::Navigate { url, .. } => {
            if url.len() > 16 * 1024
                || !url::Url::parse(url).is_ok_and(|url| {
                    matches!(url.scheme(), "http" | "https")
                        && url.host().is_some()
                        && url.username().is_empty()
                        && url.password().is_none()
                })
            {
                return Err(Failure::new(
                    ErrorCode::InvalidRequest,
                    "Navigation requires an HTTP or HTTPS URL without embedded credentials.",
                ));
            }
        }
        Request::Fill { text, .. } if text.len() > 16 * 1024 => {
            return Err(Failure::new(
                ErrorCode::InvalidRequest,
                "Browser input cannot exceed 16 KiB.",
            ));
        }
        Request::Scroll {
            delta_x, delta_y, ..
        } if delta_x.unsigned_abs() > 100_000 || delta_y.unsigned_abs() > 100_000 => {
            return Err(Failure::new(
                ErrorCode::InvalidRequest,
                "Browser scroll distance exceeds the supported range.",
            ));
        }
        _ => {}
    }
    Ok(())
}

fn screenshot(tab: Tab, encoded_png: &str) -> Result<Reply, Failure> {
    const MAX_PNG_BYTES: usize = 16 * 1024 * 1024;
    const MAX_PIXELS: u64 = 32 * 1024 * 1024;

    if encoded_png.len() > MAX_PNG_BYTES.div_ceil(3) * 4 {
        return Err(Failure::new(
            ErrorCode::CaptureFailed,
            "Browser screenshot exceeds the image size limit.",
        ));
    }
    let png = STANDARD
        .decode(encoded_png)
        .map_err(|_| Failure::new(ErrorCode::CaptureFailed, "Invalid browser screenshot."))?;
    let (width, height) = ImageReader::with_format(Cursor::new(&png), ImageFormat::Png)
        .into_dimensions()
        .map_err(|_| Failure::new(ErrorCode::CaptureFailed, "Invalid browser screenshot."))?;
    if png.len() > MAX_PNG_BYTES
        || width == 0
        || height == 0
        || u64::from(width) * u64::from(height) > MAX_PIXELS
    {
        return Err(Failure::new(
            ErrorCode::CaptureFailed,
            "Browser screenshot exceeds the image size limit.",
        ));
    }

    Ok(Reply::Screenshot {
        screenshot: Screenshot {
            tab,
            width,
            height,
            png,
        },
    })
}
