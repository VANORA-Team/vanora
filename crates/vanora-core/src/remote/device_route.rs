//! Resolve an authenticated route to the selected device before sending a request.

use std::{
    pin::Pin,
    sync::Arc,
    task::{Context as TaskContext, Poll},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use futures_util::{Sink, Stream};
use reqwest::{Method, Request, RequestBuilder, Response, Url};
use ring::digest::{Digest, SHA256, digest};
use tokio::time::{Interval, interval};
use tokio_tungstenite::tungstenite::error::ProtocolError;

use super::{
    HeaderValue, Message, RawSocket, RemoteServerClient, WebSocketError,
    devices::{Device, RemoteSwitches},
    header,
    relay::Forwarder,
};

const DEVICE_BASE: &str = "https://device.invalid/";

impl RemoteServerClient {
    pub(crate) fn for_device(device: Device) -> Result<Self> {
        ensure!(
            device.host_id.len() == 64
                && data_encoding::HEXLOWER
                    .decode(device.host_id.as_bytes())
                    .is_ok(),
            "invalid Remote device ID"
        );
        Self::from_target(Url::parse(DEVICE_BASE)?, None, Some(Arc::new(device)))
    }

    async fn select_device(&self, device: &Device, prefer_relay: bool) -> Result<Self> {
        let mut client = device.connect(prefer_relay).await?;
        ensure!(
            client.device.is_none()
                && client.base_url.scheme() == "https"
                && client.websocket_tls.is_some(),
            "expected an authenticated TLS route to the selected device"
        );
        if let Some(grant) = &self.bearer_token {
            client = client.with_bearer_token(grant)?;
        }
        Ok(client)
    }

    pub(super) async fn on_route<Input, Output, Operation: Future<Output = Result<Output>>>(
        &self,
        input: Input,
        retry_input: impl FnOnce(&Input) -> Option<Input>,
        execute: impl Fn(Self, Input) -> Operation,
    ) -> Result<Output> {
        let Some(device) = &self.device else {
            return execute(self.clone(), input).await;
        };
        let client = self.select_device(device, false).await?;
        let retry = retry_input(&input);
        let direct = client.relay.is_none();
        let result = execute(client, input).await;
        if let Some(retry) = retry
            && let Err(error) = &result
            && transport_failure(error)
        {
            let alternate = self.select_device(device, direct).await?;
            return execute(alternate, retry).await;
        }
        result
    }

    pub(super) fn route_url(&self, client: &Self, url: Url) -> Result<Url> {
        ensure!(
            url.scheme() == self.base_url.scheme() && url.authority() == self.base_url.authority(),
            "request is outside the selected Vanora server"
        );
        if self.device.is_none() {
            return Ok(url);
        }
        let mut target = client.base_url.clone();
        target.set_path(&format!(
            "{}{}",
            target.path().trim_end_matches('/'),
            url.path()
        ));
        target.set_query(url.query());
        Ok(target)
    }

    pub(super) fn authorization(&self) -> Result<HeaderValue> {
        let token = self
            .bearer_token
            .as_deref()
            .context("unresolved Remote device")?;
        let mut value = HeaderValue::from_str(&format!("Bearer {token}"))?;
        value.set_sensitive(true);
        Ok(value)
    }

    pub(super) async fn request_with<Output, Read: Future<Output = Result<Output>>>(
        &self,
        request: RequestBuilder,
        consume: impl Fn(Response) -> Read,
    ) -> Result<Output> {
        let request = request.build().context("build Vanora server request")?;
        let consume = &consume;
        self.on_route(request, clone_read, |client, mut request| async move {
            *request.url_mut() = self.route_url(&client, request.url().clone())?;
            request
                .headers_mut()
                .insert(header::AUTHORIZATION, client.authorization()?);
            let mut response = client
                .http
                .execute(request)
                .await
                .context("send authenticated request to Vanora server")?;
            if let Some(relay) = &client.relay {
                response.extensions_mut().insert(Arc::clone(relay));
            }
            consume(response).await
        })
        .await
    }
    pub(super) async fn route_access(&self) -> Result<super::RemoteAccess> {
        ensure!(self.device.is_none(), "device route is unresolved");
        let url = self.endpoint(&["v2", "access"])?;
        let response = self
            .http
            .get(url)
            .header(header::AUTHORIZATION, self.authorization()?)
            .send()
            .await?;
        let access: super::AccessResponse =
            super::read_json_with_limit(Self::check_response(response)?, 16384).await?;
        super::check_protocol_version(access.protocol_version)?;
        Ok(access.principal)
    }
}

fn clone_read(request: &Request) -> Option<Request> {
    match *request.method() {
        Method::GET | Method::HEAD => request.try_clone(),
        _ => None,
    }
}

fn transport_failure(error: &anyhow::Error) -> bool {
    error.is::<tokio::time::error::Elapsed>()
        || error.downcast_ref::<reqwest::Error>().is_some_and(|error| {
            error.is_timeout() || error.is_request() || error.is_body() || error.is_decode()
        })
        || matches!(
            error.downcast_ref::<WebSocketError>(),
            Some(
                WebSocketError::Io(_)
                    | WebSocketError::ConnectionClosed
                    | WebSocketError::Protocol(
                        ProtocolError::HandshakeIncomplete
                            | ProtocolError::ResetWithoutClosingHandshake
                    )
            )
        )
}

pub(super) struct SocketAccess {
    account: Option<Digest>,
    relay: bool,
    check: Interval,
}

impl SocketAccess {
    pub(super) fn for_route(
        target: &RemoteServerClient,
        client: &RemoteServerClient,
    ) -> Result<Option<Self>> {
        if target.device.is_none() {
            return Ok(None);
        }
        let relay = client.relay.is_some();
        let account = if client
            .bearer_token
            .as_deref()
            .is_some_and(|token| token.starts_with("vacc_"))
        {
            Some(Self::account().context("signed out of the Vanora account")?)
        } else {
            None
        };
        Ok((account.is_some() || relay).then(|| Self {
            account,
            relay,
            check: interval(Duration::from_secs(2)),
        }))
    }

    fn account() -> Option<Digest> {
        crate::runtime::account_device_key()
            .ok()
            .flatten()
            .map(|key| digest(&SHA256, &key))
    }

    fn valid(&self) -> bool {
        (!self.relay || RemoteSwitches::load().is_ok_and(|flags| flags.enabled && flags.relay))
            && self.account.is_none_or(|expected| {
                Self::account().is_some_and(|current| current.as_ref() == expected.as_ref())
            })
    }
}

pub(super) struct SessionSocket {
    socket: RawSocket,
    _relay: Option<Arc<Forwarder>>,
    access: Option<SocketAccess>,
}

impl SessionSocket {
    pub(super) fn new(
        socket: RawSocket,
        client: &RemoteServerClient,
        access: Option<SocketAccess>,
    ) -> Self {
        Self {
            socket,
            _relay: client.relay.clone(),
            access,
        }
    }
}

impl Stream for SessionSocket {
    type Item = Result<Message, WebSocketError>;

    fn poll_next(
        mut self: Pin<&mut Self>,
        context: &mut TaskContext<'_>,
    ) -> Poll<Option<Self::Item>> {
        if let Some(access) = &mut self.access
            && access.check.poll_tick(context).is_ready()
            && !access.valid()
        {
            return Poll::Ready(None);
        }
        Pin::new(&mut self.socket).poll_next(context)
    }
}

impl Sink<Message> for SessionSocket {
    type Error = WebSocketError;

    fn poll_ready(
        mut self: Pin<&mut Self>,
        context: &mut TaskContext<'_>,
    ) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.socket).poll_ready(context)
    }

    fn start_send(mut self: Pin<&mut Self>, message: Message) -> Result<(), Self::Error> {
        if self.access.as_ref().is_some_and(|access| !access.valid()) {
            return Err(WebSocketError::ConnectionClosed);
        }
        Pin::new(&mut self.socket).start_send(message)
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        context: &mut TaskContext<'_>,
    ) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.socket).poll_flush(context)
    }

    fn poll_close(
        mut self: Pin<&mut Self>,
        context: &mut TaskContext<'_>,
    ) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.socket).poll_close(context)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_safe_reads_can_be_replayed_after_transport_failure() -> Result<()> {
        for method in [
            Method::GET,
            Method::HEAD,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
        ] {
            let request = Request::new(
                method.clone(),
                Url::parse("https://device.invalid/v2/sessions")?,
            );
            assert_eq!(
                clone_read(&request).is_some(),
                matches!(method, Method::GET | Method::HEAD)
            );
        }
        assert!(transport_failure(&WebSocketError::ConnectionClosed.into()));
        assert!(!transport_failure(&anyhow::anyhow!("unauthorized")));
        Ok(())
    }

    #[test]
    fn switching_routes_preserves_the_exact_session_and_cursor() -> Result<()> {
        let device: Device = serde_json::from_value(serde_json::json!({
            "host_id": "ab".repeat(32), "name": "office", "certificate": "fixture"
        }))?;
        let target = RemoteServerClient::for_device(device)?;
        let relay = RemoteServerClient::new("http://127.0.0.1:9000/core/", "temporary")?;
        let url = Url::parse("https://device.invalid/v2/sessions/room%2F1?after=44")?;
        assert_eq!(
            target.route_url(&relay, url)?.as_str(),
            "http://127.0.0.1:9000/core/v2/sessions/room%2F1?after=44"
        );
        assert!(
            target
                .route_url(&relay, Url::parse("https://other.invalid/")?)
                .is_err()
        );
        Ok(())
    }
}
