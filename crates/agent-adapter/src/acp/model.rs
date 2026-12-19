//! Mera owns the upstream key. The agent sees a disposable bearer and
//! a stable loopback URL because TARS freezes endpoints at session creation.
use super::{CancellationToken, Result};
use axum::{
    Router,
    body::Body,
    extract::DefaultBodyLimit,
    http::{HeaderMap, StatusCode},
    response::Response,
    routing::post,
};
use reqwest::{Client, Url};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::{fs, path::Path, time::Duration};
use tokio::net::TcpListener;

pub(super) struct Model {
    pub(super) endpoint: Url,
    pub(super) name: String,
    pub(super) context_window: Option<u32>,
    pub(super) auto_compact: bool,
    pub(super) provider: String,
    pub(super) key: String,
}

pub(super) fn read(path: &Path) -> Result<toml::Value> {
    fs::read_to_string(path)
        .ok()
        .and_then(|text| toml::from_str(&text).ok())
        .ok_or("Cannot read TARS model profile or credentials")
}
impl Model {
    pub fn load(profile: &Path) -> Result<Self> {
        Self::from_config(
            &read(&profile.join("config.toml"))?,
            &profile.join("credentials.toml"),
        )
    }
    pub(super) fn metadata(config: &toml::Value) -> Result<(super::ModelFields, &str)> {
        let default = config
            .get("default_profile")
            .and_then(|v| v.as_str())
            .ok_or("Set default_profile")?;
        let item = config
            .get("profiles")
            .and_then(|p| p.get(default))
            .ok_or("Missing default profile")?;
        let field = |k: &str| {
            item.get(k)
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .ok_or("Set provider, model and endpoint")
        };
        if item.get("api_key_env").is_some() {
            return Err("Hosted TARS requires a stored credential");
        }
        let provider = field("provider")?;
        if !matches!(provider, "openai-chat" | "openai-responses") {
            return Err("Hosted TARS requires openai-chat or openai-responses");
        }
        let endpoint = Url::parse(field("endpoint")?).map_err(|_| "Invalid model endpoint")?;
        if !(endpoint.scheme() == "https"
            || endpoint.scheme() == "http" && endpoint.host_str() == Some("127.0.0.1"))
            || endpoint.password().is_some()
            || !endpoint.username().is_empty()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
        {
            return Err(
                "Use HTTPS or HTTP on 127.0.0.1 without URL credentials, query or fragment",
            );
        }

        let id = item
            .get("credential")
            .and_then(|v| v.as_str())
            .unwrap_or(default);
        let model = field("model")?;
        let context_window = item
            .get("model_limits")
            .and_then(|limits| limits.get(model))
            .and_then(|m| m.get("context_window"))
            .or_else(|| item.get("context_window"))
            .map(|v| {
                v.as_integer()
                    .and_then(|n| u32::try_from(n).ok())
                    .filter(|n| *n > 0)
                    .ok_or("Invalid context window")
            })
            .transpose()?;
        let auto_compact = item
            .get("auto_compact")
            .map(|v| v.as_bool().ok_or("Invalid auto_compact"))
            .transpose()?
            .unwrap_or(true);
        Ok((
            super::ModelFields {
                context_window,
                auto_compact,
                endpoint: endpoint.into(),
                model: model.into(),
                provider: provider.into(),
            },
            id,
        ))
    }

    pub(super) fn from_config(config: &toml::Value, path: &Path) -> Result<Self> {
        let (fields, id) = Self::metadata(config)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta = path
                .symlink_metadata()
                .map_err(|_| "Missing TARS credentials")?;
            if !meta.is_file() || meta.permissions().mode() & 0o777 != 0o600 {
                return Err("Use a regular credentials.toml with permissions 0600");
            }
        }
        let creds = read(path)?;
        let key = creds
            .get("credentials")
            .and_then(|c| c.get(id))
            .and_then(|c| c.get("api_key"))
            .and_then(|v| v.as_str())
            .filter(|k| !k.is_empty())
            .ok_or("Missing TARS API key")?;
        Ok(Self {
            endpoint: Url::parse(&fields.endpoint).map_err(|_| "Invalid model endpoint")?,
            name: fields.model,
            context_window: fields.context_window,
            auto_compact: fields.auto_compact,
            provider: fields.provider,
            key: key.into(),
        })
    }

    pub fn identity(&self) -> Vec<u8> {
        [self.endpoint.as_str(), &self.name, &self.provider]
            .join("\0")
            .into_bytes()
    }

    pub async fn start(
        self,
        store: &Path,
        port_file: &Path,
        stop: CancellationToken,
    ) -> Result<Proxy> {
        let old = match fs::read_to_string(port_file) {
            Ok(v) => Some(
                v.parse::<u16>()
                    .ok()
                    .filter(|v| *v > 0)
                    .ok_or("Invalid model proxy port")?,
            ),
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound
                    && !store.join("mera-session").exists() =>
            {
                None
            }
            _ => return Err("Missing model proxy port for saved session"),
        };
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, old.unwrap_or(0)))
            .await
            .map_err(|_| "Saved model proxy port busy. Retry later.")?;
        let port = listener
            .local_addr()
            .map_err(|_| "Cannot resolve model proxy")?
            .port();
        if old.is_none() {
            use std::io::Write;
            fs::File::create_new(port_file)
                .and_then(|mut f| f.write_all(port.to_string().as_bytes()))
                .map_err(|_| "Cannot reserve model proxy port")?;
        }
        let dir = tempfile::tempdir().map_err(|_| "Cannot create agent profile")?;
        let mut config = format!(
            "version=1\ndefault_profile='mera'\n[profiles.mera]\nprovider='{}'\nmodel={}\nendpoint='http://127.0.0.1:{port}/model'\napi_key_env='MERA_MODEL_TOKEN'\n",
            self.provider,
            toml::Value::String(self.name.clone())
        );
        if let Some(size) = self.context_window {
            config.push_str(&format!("context_window={size}\n"));
        }
        config.push_str(&format!("auto_compact={}\n", self.auto_compact));
        fs::write(dir.path().join("config.toml"), config)
            .map_err(|_| "Cannot project model configuration")?;
        let token = hex::encode(rand::random::<[u8; 32]>());
        let auth = format!("Bearer {token}");
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(900))
            .build()
            .map_err(|_| "Cannot initialize model client")?;
        let shutdown = stop.clone();
        let enabled = Arc::new(AtomicBool::new(false));
        let active = enabled.clone();
        let handler = move |headers: HeaderMap, bytes: axum::body::Bytes| {
            let allowed = active.load(Ordering::Acquire)
                && headers
                    .get("authorization")
                    .is_some_and(|v| v == auth.as_str());
            let stop = stop.clone();
            let request = client.post(self.endpoint.clone()).bearer_auth(&self.key);
            let model = self.name.clone();
            async move {
                if !allowed || stop.is_cancelled() {
                    return Err(StatusCode::UNAUTHORIZED);
                }
                let body: serde_json::Value =
                    serde_json::from_slice(&bytes).map_err(|_| StatusCode::BAD_REQUEST)?;
                if body["model"] != model {
                    return Err(StatusCode::FORBIDDEN);
                }
                // Forward exactly the JSON we inspected, including a single model field.
                let data = serde_json::to_vec(&body).map_err(|_| StatusCode::BAD_REQUEST)?;
                let response = tokio::select! {
                    _ = stop.cancelled() => return Err(StatusCode::GONE),
                    r = request.header("content-type", "application/json").body(data).send() => r.map_err(|_| StatusCode::BAD_GATEWAY)?,
                };
                if !response.status().is_success() {
                    return Err(StatusCode::BAD_GATEWAY);
                }
                let mut out = Response::builder().status(response.status());
                if let Some(ct) = response.headers().get("content-type") {
                    out = out.header("content-type", ct);
                }
                out.body(Body::from_stream(response.bytes_stream()))
                    .map_err(|_| StatusCode::BAD_GATEWAY)
            }
        };
        let app = Router::new()
            .route("/model", post(handler))
            .layer(DefaultBodyLimit::max(16 * 1024 * 1024));
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(shutdown.cancelled_owned())
                .await;
        });
        Ok(Proxy {
            port,
            dir,
            token,
            enabled,
            task,
        })
    }
}
pub(super) struct Proxy {
    pub port: u16,
    pub dir: tempfile::TempDir,
    pub token: String,
    pub enabled: Arc<AtomicBool>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Proxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn proxy_requires_current_token_and_pinned_model_and_refuses_redirects() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new()
            .route(
                "/chat",
                post(|| async { axum::response::Redirect::temporary("/other") }),
            )
            .route("/other", post(|| async { "unexpected redirect" }));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("port");
        let model = || Model {
            context_window: None,
            auto_compact: true,
            endpoint: format!("http://{addr}/chat").parse().unwrap(),
            provider: "openai-chat".into(),
            name: "test".into(),
            key: "host-only".into(),
        };
        let stop = CancellationToken::new();
        let proxy = model()
            .start(temp.path(), &file, stop.clone())
            .await
            .unwrap();
        let config = fs::read_to_string(proxy.dir.path().join("config.toml")).unwrap();
        assert!(!config.contains("host-only") && !config.contains(&proxy.token));
        let client = Client::builder().no_proxy().build().unwrap();
        let call = |token: &str, name: &str| {
            client
                .post(format!("http://127.0.0.1:{}/model", proxy.port))
                .bearer_auth(token)
                .body(serde_json::json!({"model":name}).to_string())
                .send()
        };
        assert_eq!(call("wrong", "test").await.unwrap().status(), 401);
        assert_eq!(call(&proxy.token, "test").await.unwrap().status(), 401);
        proxy.enabled.store(true, Ordering::Release);
        assert_eq!(call(&proxy.token, "other").await.unwrap().status(), 403);
        assert_eq!(call(&proxy.token, "test").await.unwrap().status(), 502);
        assert!(
            model()
                .start(temp.path(), &file, stop.clone())
                .await
                .is_err()
        );
        stop.cancel();
        server.abort();
    }
}
