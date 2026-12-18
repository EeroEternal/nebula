use std::sync::Arc;
use std::time::Duration;

use common::endpoint::ATTACHED_XENGINE_NODE;
use common::{EndpointInfo, EndpointKind, EndpointStatus, ReplicaRole};
use meta::MetaStore;

use crate::error::{CliError, CliResult};
use control::now_ms;

const TTL_MS: u64 = 15_000;

pub struct Attachment {
    base: String,
    model: String,
    client: reqwest::Client,
}

impl Attachment {
    pub fn new(url: &str, model: String) -> CliResult<Self> {
        let url =
            reqwest::Url::parse(url).map_err(|_| CliError::general("invalid --xengine-url"))?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.path() != "/"
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(CliError::general(
                "expected XEngine HTTP origin without credentials or path",
            ));
        }
        if !control::is_valid_model_uid(&model) || common::autotune::is_experiment_uid(&model) {
            return Err(CliError::general("expected a non-trial model UID of up to 63 lowercase letters, digits or hyphens, starting with a letter or digit"));
        }
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(2))
            .no_proxy()
            .build()?;
        Ok(Self {
            base: url.origin().ascii_serialization(),
            model,
            client,
        })
    }

    async fn probe(&self) -> anyhow::Result<()> {
        let ready = self
            .client
            .get(format!("{}/ready", self.base))
            .send()
            .await?;
        anyhow::ensure!(ready.status() == 200, "XEngine is not ready");
        let response = self
            .client
            .get(format!("{}/v1/models", self.base))
            .send()
            .await?;
        anyhow::ensure!(response.status() == 200, "XEngine catalog unavailable");
        let catalog: serde_json::Value = response.json().await?;
        anyhow::ensure!(
            catalog["data"].as_array().is_some_and(|models| models
                .iter()
                .any(|m| m["id"] == self.model && m["owned_by"] == "xengine")),
            "XEngine model identity mismatch"
        );
        Ok(())
    }

    async fn refresh(&self, store: &dyn MetaStore) -> CliResult<bool> {
        let key = format!("/endpoints/{}/0", self.model);
        let stats_key = format!("/stats/{}/0", self.model);
        let previous = store.get(&key).await?;
        if let Some((value, _)) = &previous {
            let ep: EndpointInfo = serde_json::from_slice(value)?;
            if ep.node_id != ATTACHED_XENGINE_NODE {
                return Err(CliError::general(
                    "XEngine model already managed by another node",
                ));
            }
        }
        if let Err(error) = self.probe().await {
            if previous.is_some() {
                store.delete(&key).await?;
                store.delete(&stats_key).await?;
                tracing::warn!(%error, "withdrew XEngine endpoint");
            } else {
                tracing::debug!(%error, "waiting for XEngine");
            }
            return Ok(false);
        }
        let info = EndpointInfo {
            node_id: ATTACHED_XENGINE_NODE.into(),
            model_uid: self.model.clone(),
            replica_id: 0,
            plan_version: 0,
            endpoint_kind: EndpointKind::NativeHttp,
            api_flavor: "openai".into(),
            engine_type: Some("xengine".into()),
            role: ReplicaRole::Mixed,
            base_url: Some(self.base.clone()),
            grpc_target: None,
            status: EndpointStatus::Ready,
            status_detail: None,
            last_heartbeat_ms: now_ms(),
        };
        store
            .put(&key, serde_json::to_vec(&info)?, Some(TTL_MS))
            .await?;
        if previous.is_none() {
            tracing::info!(model=%self.model,"registered XEngine endpoint");
        }
        if let Ok(resp) = self
            .client
            .get(format!("{}/metrics", self.base))
            .send()
            .await
        {
            if resp.status() == 200 {
                if let Ok(text) = resp.text().await {
                    let stats = common::parse_engine_metrics(
                        Some("xengine"),
                        &text,
                        &self.model,
                        0,
                        now_ms(),
                    );
                    store
                        .put(&stats_key, serde_json::to_vec(&stats)?, Some(TTL_MS))
                        .await?;
                }
            }
        }
        Ok(true)
    }

    pub async fn register_model(&self, store: &dyn MetaStore) -> CliResult {
        let now = now_ms();
        let spec = common::ModelSpec {
            model_uid: self.model.clone(),
            model_name: self.model.clone(),
            model_source: common::ModelSource::Local,
            model_path: None,
            engine_type: Some("xengine".into()),
            docker_image: None,
            config: std::env::var("NEBULA_XENGINE_TOKENIZER_MODE")
                .ok()
                .filter(|mode| mode == "deepseek_v41")
                .map(|mode| common::ModelConfig {
                    tokenizer_mode: Some(mode),
                    ..Default::default()
                }),
            labels: Default::default(),
            created_at_ms: now,
            updated_at_ms: now,
            created_by: Some(ATTACHED_XENGINE_NODE.into()),
        };
        control::put_model_spec(store, &self.model, &spec)
            .await
            .map_err(|e| CliError::general(format!("failed to register XEngine model: {e}")))
    }

    pub async fn run(self, store: Arc<dyn MetaStore>) -> CliResult {
        loop {
            self.refresh(store.as_ref()).await?;
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::get, Json, Router};
    use std::sync::atomic::{AtomicBool, Ordering};

    #[tokio::test]
    async fn only_matching_ready_xengine_is_routable() -> CliResult {
        let ready = Arc::new(AtomicBool::new(false));
        let flag = ready.clone();
        let app = Router::new()
            .route(
                "/ready",
                get(move || async move {
                    if flag.load(Ordering::SeqCst) {
                        axum::http::StatusCode::OK
                    } else {
                        axum::http::StatusCode::SERVICE_UNAVAILABLE
                    }
                }),
            )
            .route(
                "/v1/models",
                get(|| async {
                    Json(serde_json::json!({"data":[{"id":"chat","owned_by":"xengine"}]}))
                }),
            )
            .route(
                "/metrics",
                get(|| async { "xengine:num_requests_waiting 3\n" }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let task = tokio::spawn(async move { axum::serve(listener, app).await });
        let store =
            meta::LocalMetaStore::with_storage(Arc::new(meta::NullStorage), Default::default())?;
        assert!(Attachment::new(&base, "foo/bar".into()).is_err());
        let engine = Attachment::new(&base, "chat".into())?;
        assert!(!engine.refresh(&store).await?);
        ready.store(true, Ordering::SeqCst);
        assert!(
            !Attachment::new(&base, "wrong".into())?
                .refresh(&store)
                .await?
        );
        assert!(engine.refresh(&store).await?);
        assert!(store.get("/endpoints/chat/0").await?.is_some());
        let (bytes, _) = store
            .get("/stats/chat/0")
            .await?
            .ok_or_else(|| anyhow::anyhow!("missing stats"))?;
        assert_eq!(
            serde_json::from_slice::<common::EndpointStats>(&bytes)?.pending_requests,
            3
        );
        ready.store(false, Ordering::SeqCst);
        assert!(!engine.refresh(&store).await?);
        assert!(store.get("/endpoints/chat/0").await?.is_none());
        assert!(store.get("/stats/chat/0").await?.is_none());
        task.abort();
        Ok(())
    }
}
