use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;

#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),

    #[error("http client error: {0}")]
    Http(#[from] reqwest::Error),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("config error: {0}")]
    Config(String),

    #[error("invalid input: {0}")]
    BadRequest(String),

    #[error("blocked url: {0}")]
    Blocked(String),

    #[error("unauthorized")]
    Unauthorized,

    #[error("forbidden")]
    Forbidden,

    #[error("not found")]
    NotFound,

    #[error("pipeline error: {0}")]
    Pipeline(String),

    /// Fallades del proveïdor LLM (timeout, cos no desxifrable, resposta buida,
    /// circuit obert / cooldown...). Es distingeixen de les fallades de *link*
    /// perquè NO han de comptar com a fallada de la URL (no auto-blocklist) ni
    /// enganxar l'admin per cada link: són problemes transitoris del model.
    #[error("llm error: {0}")]
    Llm(String),

    #[error("git error: {0}")]
    Git(String),
}

pub type Result<T, E = AppError> = std::result::Result<T, E>;

/// Codi HTTP que indica un error permanent per a una URL (reintentar-lo no
/// canvia res). 408 (timeout), 425 (too early) i 429 (rate limit) són
/// transitoris i no hi entren.
pub fn is_permanent_http_status(code: u16) -> bool {
    (400..500).contains(&code) && !matches!(code, 408 | 425 | 429)
}

impl AppError {
    /// Cert si reintentar la mateixa URL no té sentit: error HTTP definitiu
    /// (404/410/401/403/451/405...) o un error de pipeline conegut com a mort
    /// (vídeo no disponible/esborrat, repo git inexistent, host inexistent...).
    /// Els errors del LLM i els timeout/xarxa transitoris retornen `false`.
    pub fn is_permanent(&self) -> bool {
        match self {
            AppError::Http(e) => e
                .status()
                .map(|s| is_permanent_http_status(s.as_u16()))
                .unwrap_or(false),
            AppError::Pipeline(msg) => {
                let m = msg.to_ascii_lowercase();
                const PERMANENT: &[&str] = &[
                    "this video is unavailable",
                    "video unavailable",
                    "private video",
                    "has been removed",
                    "no video formats found",
                    "unsupported url",
                    "not available in your country",
                    "age-restricted",
                    "repository not found",
                    "does not appear to be a git repository",
                    "no address associated with hostname",
                    "body too large",
                ];
                if PERMANENT.iter().any(|p| m.contains(p)) {
                    return true;
                }
                // git: "fatal: repository '...' not found" / "remote: Not Found"
                m.contains("not found")
                    && (m.contains("fatal: repository") || m.contains("remote: not found"))
            }
            _ => false,
        }
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let status = match &self {
            AppError::BadRequest(_) => StatusCode::BAD_REQUEST,
            AppError::Blocked(_) => StatusCode::BAD_REQUEST,
            AppError::Unauthorized => StatusCode::UNAUTHORIZED,
            AppError::Forbidden => StatusCode::FORBIDDEN,
            AppError::NotFound => StatusCode::NOT_FOUND,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        // Log internals, never leak details on 500.
        if status == StatusCode::INTERNAL_SERVER_ERROR {
            tracing::error!(error = %self, "request failed");
        }
        let msg = match status {
            StatusCode::INTERNAL_SERVER_ERROR => "internal server error".to_string(),
            _ => self.to_string(),
        };
        (status, Json(json!({ "error": msg }))).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permanent_http_statuses_exclude_transient_ones() {
        for code in [400, 401, 403, 404, 405, 410, 451] {
            assert!(is_permanent_http_status(code), "{code} ha de ser permanent");
        }
        for code in [408, 425, 429, 500, 502, 503, 504] {
            assert!(!is_permanent_http_status(code), "{code} no és permanent");
        }
    }

    #[test]
    fn pipeline_permanent_patterns_are_detected() {
        let dead_video = AppError::Pipeline(
            "yt-dlp failed: ERROR: [youtube] abc: This video is unavailable".into(),
        );
        let dead_repo = AppError::Pipeline(
            "git failed: fatal: repository 'https://github.com/x/y' not found".into(),
        );
        assert!(dead_video.is_permanent());
        assert!(dead_repo.is_permanent());

        let timeout = AppError::Pipeline("git: timeout".into());
        let llm = AppError::Llm("timeout".into());
        assert!(!timeout.is_permanent());
        assert!(!llm.is_permanent());
    }
}
