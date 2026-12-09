//! Type-erased streaming callbacks shared by every provider adapter.
//!
//! Each adapter's streaming code is large. Taking the caller's text and stream
//! event closures as generic parameters made the compiler emit a separate copy
//! of every adapter for each distinct caller, so the adapters take trait
//! objects instead and only [`super::ProviderClient`] keeps a thin generic
//! entry point.

use anyhow::Result;

use crate::runtime::AssistantStreamEvent;

/// Receives each visible assistant text fragment as it streams.
///
/// The callback is `Send` so adapter futures stay `Send` and can run inside
/// spawned tasks and boxed `Send` futures.
pub(crate) type TextCallback<'a> = dyn FnMut(&str) -> Result<()> + Send + 'a;

/// Receives each normalized assistant stream event.
pub(crate) type StreamEventCallback<'a> = dyn FnMut(AssistantStreamEvent) -> Result<()> + Send + 'a;
