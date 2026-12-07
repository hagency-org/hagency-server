//! `/readyz`: the startup AS roundtrip latch, then current dependency health.
//!
//! Before the startup roundtrip is proven nothing else is consulted. After it,
//! every request reports the last result of cheap dependency checks (one
//! `SELECT 1` each). Results are cached for a few seconds and concurrent
//! probes share one evaluation, so probe frequency never multiplies database
//! load; each check is bounded by its own timeout.
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use salvo::prelude::*;
use serde_json::{Map, Value, json};

use crate::Result;

/// How long one evaluation of the dependency checks answers later probes.
pub(crate) const CACHE_TTL: Duration = Duration::from_secs(5);
/// Upper bound for one dependency check, so a hung connection reads as down.
pub(crate) const CHECK_TIMEOUT: Duration = Duration::from_secs(2);

/// A cheap, side-effect-free check of one dependency.
pub type DependencyCheck =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Result<()>> + Send>> + Send + Sync>;

type Outcome = Arc<Vec<(&'static str, bool)>>;

#[derive(Clone)]
pub(crate) struct Readiness {
    startup: Arc<AtomicBool>,
    checks: Arc<[(&'static str, DependencyCheck)]>,
    // Held across an evaluation: concurrent probes wait for it, then reuse it.
    cache: Arc<tokio::sync::Mutex<Option<(Instant, Outcome)>>>,
    ttl: Duration,
    timeout: Duration,
}

impl Readiness {
    pub(crate) fn new(
        startup: Arc<AtomicBool>,
        checks: Vec<(&'static str, DependencyCheck)>,
        ttl: Duration,
        timeout: Duration,
    ) -> Self {
        Self {
            startup,
            checks: checks.into(),
            cache: Default::default(),
            ttl,
            timeout,
        }
    }

    async fn dependencies(&self) -> Outcome {
        let mut cache = self.cache.lock().await;
        if let Some((at, outcome)) = cache.as_ref()
            && at.elapsed() < self.ttl
        {
            return outcome.clone();
        }
        let mut running = tokio::task::JoinSet::new();
        for (index, (name, check)) in self.checks.iter().enumerate() {
            let (name, check, timeout) = (*name, check.clone(), self.timeout);
            running.spawn(async move {
                let healthy = match tokio::time::timeout(timeout, check()).await {
                    Ok(Ok(())) => true,
                    Ok(Err(error)) => {
                        tracing::warn!(dependency = name, error = %error, "Readiness dependency check failed");
                        false
                    }
                    Err(_) => {
                        tracing::warn!(dependency = name, "Readiness dependency check timed out");
                        false
                    }
                };
                (index, name, healthy)
            });
        }
        let mut results = Vec::with_capacity(self.checks.len());
        while let Some(joined) = running.join_next().await {
            // A panicking check counts as an unavailable dependency.
            if let Ok(result) = joined {
                results.push(result);
            }
        }
        let outcome: Outcome = Arc::new(
            self.checks
                .iter()
                .enumerate()
                .map(|(index, (name, _))| {
                    let healthy = results.iter().any(|(i, _, ok)| *i == index && *ok);
                    (*name, healthy)
                })
                .collect(),
        );
        *cache = Some((Instant::now(), outcome.clone()));
        outcome
    }
}

#[handler]
impl Readiness {
    async fn handle(&self, res: &mut Response) {
        res.add_header("cache-control", "no-store", true).ok();
        if !self.startup.load(Ordering::Acquire) {
            res.status_code(StatusCode::SERVICE_UNAVAILABLE);
            res.render(Json(json!({"startupRoundtripConfirmed":false})));
            return;
        }
        let outcome = self.dependencies().await;
        let ready = outcome.iter().all(|(_, healthy)| *healthy);
        let dependencies: Map<String, Value> = outcome
            .iter()
            .map(|(name, healthy)| {
                let state = if *healthy { "ok" } else { "unavailable" };
                ((*name).to_owned(), Value::from(state))
            })
            .collect();
        res.status_code(if ready {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        });
        res.render(Json(
            json!({"startupRoundtripConfirmed":true,"dependencies":dependencies}),
        ));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use salvo::Service;
    use salvo::test::{ResponseExt, TestClient};

    use super::*;
    use crate::Error;

    fn switch(up: Arc<AtomicBool>, calls: Arc<AtomicUsize>) -> DependencyCheck {
        Arc::new(move || {
            let (up, calls) = (up.clone(), calls.clone());
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                if up.load(Ordering::Acquire) {
                    Ok(())
                } else {
                    Err(Error::Unavailable("database_unavailable"))
                }
            })
        })
    }

    async fn probe(service: &Service) -> (StatusCode, Value) {
        let mut response = TestClient::get("http://localhost/readyz")
            .send(service)
            .await;
        let status = response.status_code.unwrap();
        (status, response.take_json::<Value>().await.unwrap())
    }

    fn service(readiness: Readiness) -> Service {
        Service::new(Router::with_path("readyz").get(readiness))
    }

    #[tokio::test]
    async fn readiness_follows_dependency_health_after_the_startup_latch() {
        let startup = Arc::new(AtomicBool::new(false));
        let up = Arc::new(AtomicBool::new(true));
        let calls = Arc::new(AtomicUsize::new(0));
        let service = service(Readiness::new(
            startup.clone(),
            vec![("database", switch(up.clone(), calls.clone()))],
            Duration::ZERO,
            CHECK_TIMEOUT,
        ));
        let (status, body) = probe(&service).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body, json!({"startupRoundtripConfirmed":false}));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "startup gating precedes dependency checks"
        );
        startup.store(true, Ordering::Release);
        let (status, body) = probe(&service).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!({"startupRoundtripConfirmed":true,"dependencies":{"database":"ok"}})
        );
        up.store(false, Ordering::Release);
        let (status, body) = probe(&service).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            body,
            json!({"startupRoundtripConfirmed":true,"dependencies":{"database":"unavailable"}})
        );
        up.store(true, Ordering::Release);
        let (status, _) = probe(&service).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn readiness_caches_dependency_results_between_probes() {
        let up = Arc::new(AtomicBool::new(true));
        let calls = Arc::new(AtomicUsize::new(0));
        let service = service(Readiness::new(
            Arc::new(AtomicBool::new(true)),
            vec![("database", switch(up.clone(), calls.clone()))],
            Duration::from_millis(300),
            CHECK_TIMEOUT,
        ));
        assert_eq!(probe(&service).await.0, StatusCode::OK);
        up.store(false, Ordering::Release);
        for _ in 0..5 {
            assert_eq!(probe(&service).await.0, StatusCode::OK);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1, "probes reuse one result");
        tokio::time::sleep(Duration::from_millis(350)).await;
        assert_eq!(probe(&service).await.0, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn readiness_treats_a_hung_dependency_as_unavailable() {
        let hung: DependencyCheck = Arc::new(|| Box::pin(std::future::pending()));
        let calls = Arc::new(AtomicUsize::new(0));
        let service = service(Readiness::new(
            Arc::new(AtomicBool::new(true)),
            vec![
                ("database", switch(Arc::new(AtomicBool::new(true)), calls)),
                ("pasion", hung),
            ],
            Duration::ZERO,
            Duration::from_millis(50),
        ));
        let (status, body) = tokio::time::timeout(Duration::from_secs(2), probe(&service))
            .await
            .unwrap();
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            body["dependencies"],
            json!({"database":"ok","pasion":"unavailable"})
        );
    }
}
