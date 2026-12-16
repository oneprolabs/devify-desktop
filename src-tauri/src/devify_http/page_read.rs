//! Bounded backup requests for small interactive reads. Both attempts are
//! owned by the caller: navigating away cannot leave a detached task.
use crate::{
    diagnostics::HttpAttempt,
    http_client::{DevifyClient, ProxyUse, SystemClient},
    network_connection,
};
use reqwest::{RequestBuilder, Response, Url};
use std::{future::Future, path::Path, time::Duration};
use tokio::sync::Semaphore;

// Only accelerate a return to direct after Auto previously chose a proxy.
pub(super) fn delay(returning_to_direct: bool) -> Duration {
    Duration::from_millis(if returning_to_direct { 400 } else { 1500 })
}
static SLOTS: Semaphore = Semaphore::const_new(2);

pub(crate) fn is_page_read(path: &str) -> bool {
    if matches!(
        path,
        "/api/v1/auth/desktop/config"
            | "/api/v1/auth/user"
            | "/api/v1/me/entitlements"
            | "/api/v1/spaces"
    ) {
        return true;
    }
    let Some(resource) = path.strip_prefix("/api/v1/") else {
        return false;
    };
    let id = |value: &str| value.parse::<u64>().is_ok_and(|n| n > 0);
    let mut parts = resource.split('/');
    match (parts.next(), parts.next(), parts.next()) {
        (Some("events" | "reports"), Some(item), None) => id(item),
        (Some("events"), Some(item), Some("notes")) => id(item) && parts.next().is_none(),
        (Some("spaces"), Some(space), Some(kind)) if !space.is_empty() => {
            match (kind, parts.next(), parts.next()) {
                ("events" | "reports" | "conversations" | "event-relations", None, None) => true,
                ("conversations", Some(item), None | Some("messages")) => {
                    id(item) && parts.next().is_none()
                }
                _ => false,
            }
        }
        _ => false,
    }
}

pub(super) struct Backup<'a> {
    pub builder: RequestBuilder,
    pub attempt: HttpAttempt<'a>,
    pub pool: Option<SystemClient>,
    _permit: tokio::sync::SemaphorePermit<'static>,
}

pub(super) fn backup<'a>(
    profile: &DevifyClient,
    root: &Path,
    first: HttpAttempt<'a>,
    generation: u64,
    fallback: Option<&(RequestBuilder, Url, ProxyUse)>,
    next: &RequestBuilder,
) -> Option<Backup<'a>> {
    let permit = SLOTS.try_acquire().ok()?;
    if network_connection::load(root).ok()? != first.mode {
        return None;
    }
    let (builder, proxy, route) = match fallback {
        Some((builder, _, ProxyUse::None)) => (builder, ProxyUse::None, "fallback_direct"),
        Some((builder, _, proxy)) => (builder, *proxy, "fallback_system"),
        None => (next, first.proxy, "fresh_system"),
    };
    let (builder, pool) = if proxy == ProxyUse::None {
        if !crate::http_client::proxy_generation_matches(generation) {
            return None;
        }
        (builder.try_clone()?, None)
    } else {
        let (builder, pool) = profile.fresh_proxy_read(builder.try_clone()?, generation, proxy)?;
        (builder, Some(pool))
    };
    Some(Backup {
        builder,
        attempt: HttpAttempt {
            route,
            proxy,
            ..first
        },
        pool,
        _permit: permit,
    })
}

type Outcome = Result<Response, reqwest::Error>;

fn definitive(result: &Outcome) -> bool {
    result.as_ref().is_ok_and(|r| {
        !super::transient_status(r.status())
            || r.headers().contains_key(reqwest::header::RETRY_AFTER)
    })
}

/// A fast transport error must not cancel a working request. Never issue a
/// third attempt and never treat a denial as proof of a healthy alternate.
pub(super) async fn race(
    primary: impl Future<Output = Outcome>,
    second: impl Future<Output = Outcome>,
) -> (Outcome, bool) {
    tokio::pin!(primary, second);
    let (first, other) = tokio::select! {
        biased;
        result = &mut primary => {
            if definitive(&result) { return (result,false); }
            (result,second.await)
        }
        result = &mut second => {
            if definitive(&result) {
                let healthy = result.as_ref().is_ok_and(|r| r.status().is_success());
                return (result,healthy);
            }
            (primary.await,result)
        }
    };
    if definitive(&other) || (first.is_err() && other.is_ok()) {
        let healthy = other.as_ref().is_ok_and(|r| r.status().is_success());
        (other, healthy)
    } else {
        (first, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::ready;

    #[test]
    fn only_interactive_reads_are_eligible() {
        for path in [
            "/api/v1/auth/desktop/config",
            "/api/v1/spaces",
            "/api/v1/auth/user",
            "/api/v1/me/entitlements",
            "/api/v1/spaces/3/conversations",
            "/api/v1/spaces/3/conversations/4/messages",
            "/api/v1/spaces/3/events",
            "/api/v1/spaces/3/reports",
            "/api/v1/events/2/notes",
            "/api/v1/reports/5",
        ] {
            assert!(is_page_read(path), "{path}");
        }
        for path in [
            "/api/v1/auth/desktop/token",
            "/api/v1/auth/token/refresh",
            "/api/v1/spaces/3/chat/uploads",
            "/api/v1/spaces/3/reports/export",
            "/api/v1/spaces/3/conversations/2/messages/42",
            "/api/v1/events/manual",
        ] {
            assert!(!is_page_read(path), "{path}");
        }
    }

    #[test]
    fn transient_failure_keeps_the_other_read_but_denial_and_backoff_stop_it() {
        let reply = |status| {
            Ok(hyper::Response::builder()
                .status(status)
                .body("")
                .unwrap()
                .into())
        };
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                for (first, second, expected, alternate) in [
                    (503, 200, 200, true),
                    (401, 200, 401, false),
                    (200, 503, 200, false),
                ] {
                    let (result, won) = race(ready(reply(first)), ready(reply(second))).await;
                    assert_eq!(result.unwrap().status(), expected);
                    assert_eq!(won, alternate);
                }
                let limited = hyper::Response::builder()
                    .status(429)
                    .header("Retry-After", "5")
                    .body("")
                    .unwrap()
                    .into();
                let (result, won) = race(ready(Ok(limited)), ready(reply(200))).await;
                assert_eq!(result.unwrap().status(), 429);
                assert!(!won);
            });
    }
}
