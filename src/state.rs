use crate::config::Config;
use crate::jmap::JmapClient;
use sqlx::mysql::MySqlPool;
use std::sync::Arc;

#[derive(Clone)]
pub struct AppState {
    pub pool: MySqlPool,
    pub cfg: Arc<Config>,
    pub jmap: Arc<JmapClient>,
}
