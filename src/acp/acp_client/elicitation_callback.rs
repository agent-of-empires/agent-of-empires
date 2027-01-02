//! Explicit paste-back delivery for a pending URL elicitation.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use reqwest::Url;

use super::pending::{self, PendingRequestPublication, PendingResolver, PendingResponders};
use super::{AcpClient, AcpError};
use crate::acp::approvals::Nonce;
use crate::acp::elicitations::{ElicitationKind, ElicitationResolution};

const CALLBACK_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ElicitationCallbackError {
    #[error("This link does not support pasting a sign-in address. The question is still waiting. Use the original link instead.")]
    Unsupported,
    #[error("That address does not match this sign-in request. The question is still waiting. Copy the full address from the failed redirect and try again.")]
    Invalid,
    #[error("Sign-in addresses cannot be forwarded for a sandboxed Session. The question is still waiting. Use a sign-in method supported inside the sandbox.")]
    Sandbox,
    #[error("This sign-in address points to the Daemon, so it was not sent. The question is still waiting. Use the original link instead.")]
    DaemonPort,
    #[error("Delivery of the sign-in address was not confirmed. Check whether sign-in completed before sending the address again.")]
    Failed,
    #[error("A sign-in address is already being sent for this question. Wait for it to finish before trying again.")]
    Busy,
}

struct Forwarding(Arc<AtomicBool>);

impl Drop for Forwarding {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Freeze the exact responder as well as its native decision custody before any
/// lock wait. A same-nonce replacement must never inherit an admitted delivery.
pub(super) struct CallbackRequest {
    publication: Option<Arc<PendingRequestPublication>>,
    pub(super) in_flight: Arc<AtomicBool>,
    removed: tokio_util::sync::CancellationToken,
}

impl CallbackRequest {
    pub(super) fn matches_publication(
        &self,
        current: Option<&Arc<PendingRequestPublication>>,
    ) -> bool {
        match (self.publication.as_ref(), current) {
            (Some(expected), Some(current)) => Arc::ptr_eq(expected, current),
            (None, None) => true,
            _ => false,
        }
    }

    async fn with_responder<T>(
        &self,
        pending: &PendingResponders,
        nonce: &Nonce,
        use_responder: impl FnOnce(&PendingResolver) -> Result<T, AcpError>,
    ) -> Result<T, AcpError> {
        let (map, _guard) = match &self.publication {
            Some(publication) => {
                publication.check_callback_target()?;
                let (map, native, registry) = publication
                    .lock_responders_for_publication(pending)
                    .await
                    .map_err(Self::guard_refusal)?;
                (map, Some((native, registry)))
            }
            None => (pending.lock().await, None),
        };
        let responder = map.get(nonce).ok_or(AcpError::UnknownNonce)?;
        let PendingResolver::Elicitation {
            callback_in_flight, ..
        } = &responder.resolver
        else {
            return Err(AcpError::UnknownNonce);
        };
        if !self.matches_publication(responder.publication.as_ref())
            || !responder.is_live()
            || !Arc::ptr_eq(&self.in_flight, &callback_in_flight.in_flight)
        {
            return Err(AcpError::UnknownNonce);
        }
        use_responder(&responder.resolver)
    }

    pub(super) fn guard_refusal(error: anyhow::Error) -> AcpError {
        if matches!(
            error.downcast_ref::<AcpError>(),
            Some(AcpError::UnknownNonce | AcpError::AgentExited)
        ) {
            AcpError::UnknownNonce
        } else {
            // Failing to verify custody is not proof that the responder is gone.
            // This guard is also used for settlement after the address may have been sent.
            ElicitationCallbackError::Failed.into()
        }
    }

    async fn cancelled(&self) {
        tokio::select! {
            _ = self.removed.cancelled() => {},
            _ = async {
                match &self.publication {
                    Some(publication) => publication.callback_invalid().await,
                    None => std::future::pending().await,
                }
            } => {},
        }
    }
}

fn parse_url(input: &str) -> Option<Url> {
    if input
        .bytes()
        .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
    {
        return None;
    }
    let (_, rest) = input.split_once("://")?;
    if rest.split(['/', '?', '#']).next()?.contains('@') {
        return None;
    }
    Url::parse(input).ok()
}

fn unique_query(url: &Url) -> Option<BTreeMap<String, String>> {
    let mut values = BTreeMap::new();
    for (key, value) in url.query_pairs() {
        if values
            .insert(key.into_owned(), value.into_owned())
            .is_some()
        {
            return None;
        }
    }
    Some(values)
}

fn without_userinfo_or_fragment(url: &Url) -> bool {
    url.username().is_empty() && url.password().is_none() && url.fragment().is_none()
}

fn loopback_address(url: &Url) -> Option<SocketAddr> {
    if url.scheme() != "http" || !without_userinfo_or_fragment(url) {
        return None;
    }
    let host = url.host_str()?;
    let ip = if host == "localhost" {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    } else {
        host.trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<IpAddr>()
            .ok()?
    };
    ip.is_loopback()
        .then(|| SocketAddr::new(ip, url.port_or_known_default().unwrap()))
}

fn validate_callback(
    authorization_url: &str,
    callback_url: &str,
    blocked_ports: &[u16],
) -> Result<(Url, SocketAddr), ElicitationCallbackError> {
    use ElicitationCallbackError::{Invalid, Unsupported};
    let authorization = parse_url(authorization_url).ok_or(Unsupported)?;
    if !matches!(authorization.scheme(), "http" | "https")
        || !without_userinfo_or_fragment(&authorization)
    {
        return Err(Unsupported);
    }
    let mut state = None;
    let mut redirect = None;
    for (key, value) in authorization.query_pairs() {
        let binding = match key.as_ref() {
            "state" => &mut state,
            "redirect_uri" => &mut redirect,
            _ => continue,
        };
        if binding.replace(value).is_some() {
            return Err(Unsupported);
        }
    }
    let state = state
        .as_deref()
        .filter(|state| !state.is_empty())
        .ok_or(Unsupported)?;
    let redirect = parse_url(redirect.as_deref().ok_or(Unsupported)?).ok_or(Unsupported)?;
    let address = loopback_address(&redirect).ok_or(Unsupported)?;
    if blocked_ports.contains(&address.port()) {
        return Err(ElicitationCallbackError::DaemonPort);
    }
    let fixed = unique_query(&redirect).ok_or(Unsupported)?;
    // These are response fields, not part of a registered redirect target.
    if fixed.contains_key("code")
        || fixed.contains_key("error")
        || fixed.get("state").is_some_and(|value| value != state)
    {
        return Err(Unsupported);
    }
    let callback = parse_url(callback_url).ok_or(Invalid)?;
    if !without_userinfo_or_fragment(&callback)
        || callback.scheme() != redirect.scheme()
        || callback.host_str() != redirect.host_str()
        || callback.port_or_known_default() != redirect.port_or_known_default()
        || callback.path() != redirect.path()
    {
        return Err(Invalid);
    }
    let response = unique_query(&callback).ok_or(Invalid)?;
    if response.get("state").map(String::as_str) != Some(state)
        || !response.get("code").is_some_and(|code| !code.is_empty())
        || response.contains_key("error")
        || fixed
            .iter()
            .any(|(key, value)| response.get(key) != Some(value))
    {
        return Err(Invalid);
    }
    Ok((callback, address))
}

async fn deliver_callback(
    url: Url,
    address: SocketAddr,
    timeout: Duration,
) -> Result<(), ElicitationCallbackError> {
    // The URL remains intact for the Host header, but localhost never reaches DNS.
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .resolve_to_addrs(
            "localhost",
            &[
                SocketAddr::new(Ipv6Addr::LOCALHOST.into(), address.port()),
                SocketAddr::new(Ipv4Addr::LOCALHOST.into(), address.port()),
            ],
        )
        .timeout(timeout)
        .build()
        .map_err(|_| ElicitationCallbackError::Failed)?;
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|_| ElicitationCallbackError::Failed)?;
    // Never read or report a response body: it may contain credentials.
    if !response.status().is_success() && !response.status().is_redirection() {
        return Err(ElicitationCallbackError::Failed);
    }
    Ok(())
}

impl AcpClient {
    pub(in crate::acp) async fn forward_elicitation_callback(
        &self,
        nonce: Nonce,
        callback_url: &str,
        blocked_ports: &[u16],
    ) -> Result<(), AcpError> {
        self.ensure_available()?;
        forward_elicitation_callback(&self.pending_responders, nonce, callback_url, blocked_ports)
            .await
    }
}

/// Deliver only for the exact live, published request, including an Original
/// constructor callback that does not yet have Current session authority.
pub async fn forward_elicitation_callback(
    pending: &PendingResponders,
    nonce: Nonce,
    callback_url: &str,
    blocked_ports: &[u16],
) -> Result<(), AcpError> {
    forward_callback_with_timeout(
        pending,
        nonce,
        callback_url,
        blocked_ports,
        CALLBACK_TIMEOUT,
        #[cfg(any(test, debug_assertions))]
        None,
        #[cfg(any(test, debug_assertions))]
        None,
    )
    .await
}

pub(super) async fn forward_callback_with_timeout(
    pending: &PendingResponders,
    nonce: Nonce,
    callback_url: &str,
    blocked_ports: &[u16],
    timeout: Duration,
    #[cfg(any(test, debug_assertions))] before_send: Option<super::SdkTestGate>,
    #[cfg(any(test, debug_assertions))] after_delivery: Option<super::SdkTestGate>,
) -> Result<(), AcpError> {
    let request = {
        let map = pending.lock().await;
        let responder = map.get(&nonce).ok_or(AcpError::UnknownNonce)?;
        let PendingResolver::Elicitation {
            callback_in_flight, ..
        } = &responder.resolver
        else {
            return Err(AcpError::UnknownNonce);
        };
        CallbackRequest {
            publication: responder.publication.clone(),
            in_flight: Arc::clone(&callback_in_flight.in_flight),
            removed: callback_in_flight.removed.clone(),
        }
    };
    let (url, address) = tokio::select! {
        biased;
        _ = request.cancelled() => return Err(AcpError::UnknownNonce),
        result = request.with_responder(pending, &nonce, |resolver| {
            let PendingResolver::Elicitation { elicitation, .. } = resolver else {
                unreachable!("checked by with_responder");
            };
            let ElicitationKind::Url { url, .. } = &elicitation.kind else {
                return Err(ElicitationCallbackError::Unsupported.into());
            };
            let target = validate_callback(url, callback_url, blocked_ports)?;
            request.in_flight
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .map_err(|_| ElicitationCallbackError::Busy)?;
            Ok(target)
        }) => result?,
    };
    let _forwarding = Forwarding(Arc::clone(&request.in_flight));
    tokio::select! {
        biased;
        _ = request.cancelled() => Err(AcpError::UnknownNonce),
        result = async {
            #[cfg(any(test, debug_assertions))]
            if let Some((entered, release)) = before_send {
                _ = entered.send(());
                _ = release.await;
            }
            // Revalidate after every pre-send wait. Native and registry guards
            // never cross the HTTP await. Cancellation also drops an in-flight
            // send; bytes already transmitted to Native cannot be unsent.
            request.with_responder(pending, &nonce, |_| Ok(())).await?;
            deliver_callback(url, address, timeout).await?;
            #[cfg(any(test, debug_assertions))]
            if let Some((entered, release)) = after_delivery {
                _ = entered.send(());
                _ = release.await;
            }
            // Resolution may wait for custody again after HTTP succeeds. Once
            // it removes the responder, the synchronous send completes in the
            // same poll, so the removal signal cannot cancel its own decision.
            pending::resolve_elicitation_with_callback(
                pending,
                &nonce,
                ElicitationResolution::Open,
                Some(&request),
            )
            .await
        } => result,
    }
}

#[cfg(test)]
mod tests;
