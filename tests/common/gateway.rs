//! A gateway in memory and its log, for tests that are a process of their own
//! so that their global subscriber sees every event; see `policy_logs.rs`.

use std::sync::{Arc, Mutex};

use xolotl::config::Config;
use xolotl::db::Db;
use xolotl::gateway::Gateway;
use xolotl::keys::KeyManager;
use xolotl::limits::Limiter;
use xolotl::mcp::McpHub;
use xolotl::secrets::Secrets;
use xolotl::server::AppState;
use xolotl::subscription::Subscriptions;

#[derive(Clone, Default)]
pub struct Logs(Arc<Mutex<Vec<u8>>>);

impl Logs {
    /// Everything this process logs from now on.
    pub fn capture() -> Self {
        let logs = Self::default();
        let writer = logs.clone();
        tracing_subscriber::fmt().with_writer(move || writer.clone()).with_ansi(false).init();
        logs
    }
    pub fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
    /// The one log line that holds a message.
    pub fn line(&self, message: &str) -> String {
        let text = self.text();
        let found: Vec<&str> = text.lines().filter(|l| l.contains(message)).collect();
        assert_eq!(found.len(), 1, "{message}: {text}");
        found[0].to_string()
    }
}

impl std::io::Write for Logs {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub async fn state(cfg: Config, secrets: Secrets, db: Db) -> AppState {
    let http = xolotl::proxy::upstream_client(std::time::Duration::from_secs(5)).unwrap();
    let keys = Arc::new(KeyManager::new(secrets.clone()));
    let limiter = Arc::new(Limiter::default());
    let gateway = Gateway::new(&cfg.gateway, secrets.clone(), http.clone(), db.clone()).with_limiter(limiter.clone());
    let catalog = Arc::new(xolotl::catalog::ModelCatalog::new(cfg.catalog.clone(), gateway.kinds()).with_db(db.clone()).await);
    let gateway = Arc::new(gateway.with_catalog(catalog.clone()));
    let subs = Arc::new(
        Subscriptions::new(cfg.subscription.clone(), db.clone(), secrets.clone(), http.clone())
            .with_limiter(limiter.clone())
            .with_catalog(catalog.clone()),
    );
    let mcp = Arc::new(McpHub::new(&cfg, secrets.clone(), db.clone()));
    let trust = Arc::new(xolotl::trust::Trust::new(&cfg, secrets.clone()));
    let scores = Arc::new(xolotl::scores::Scores::new(cfg.scores.clone(), db.clone(), secrets.clone(), http.clone()));
    AppState {
        cfg: Arc::new(cfg),
        db,
        secrets,
        keys,
        subs,
        gateway,
        catalog,
        vault: None,
        sessions: Default::default(),
        mcp,
        limiter,
        holds: Default::default(),
        export: None,
        scores,
        trust,
    }
}
