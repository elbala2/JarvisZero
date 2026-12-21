//! Modelos por prioridad y cambio al siguiente cuando uno llega a su límite.
//!
//! Un candidato es «programa:modelo» («claude:opus», «codex», «opencode:opencode/x:free»; solo se
//! parte por los primeros dos puntos). Los agotados se guardan en disco con la hora hasta la que no
//! se vuelven a probar, así valen para todas las ejecuciones (terminal, ACP, varios clientes).

use serde_json::{Value, json};
use std::path::PathBuf;

pub const ENGINES: &[&str] = &[
    "claude",
    "claude-api",
    "codex",
    "codex-api",
    "antigravity",
    "antigravity-api",
    "opencode",
    "local",
];

#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    /// Programa, con «-api» si usa la clave de API en vez de la cuenta.
    pub engine: String,
    /// Vacío = el modelo por defecto del programa.
    pub model: String,
}

impl Candidate {
    pub fn parse(entry: &str) -> Option<Candidate> {
        let (engine, model) = entry.trim().split_once(':').unwrap_or((entry.trim(), ""));
        let c = Candidate {
            engine: engine.trim().to_lowercase(),
            model: model.trim().to_string(),
        };
        ENGINES.contains(&c.engine.as_str()).then_some(c)
    }

    /// El programa de terminal que lo atiende («codex-api» → «codex»).
    pub fn program(&self) -> &str {
        self.engine.strip_suffix("-api").unwrap_or(&self.engine)
    }

    pub fn api(&self) -> bool {
        self.engine.ends_with("-api")
    }

    pub fn key(&self) -> String {
        if self.model.is_empty() {
            self.engine.clone()
        } else {
            format!("{}:{}", self.engine, self.model)
        }
    }

    pub fn name(&self) -> String {
        let program = match self.program() {
            "claude" => "Claude",
            "codex" => "Codex",
            "antigravity" => "Antigravity",
            "opencode" => "OpenCode",
            "local" => "Modelo local",
            other => other,
        };
        format!("{program} {}", self.model).trim().to_string()
    }
}

/// La lista sin repetidos ni programas desconocidos.
pub fn chain(entries: &[String]) -> Vec<Candidate> {
    let mut out: Vec<Candidate> = Vec::new();
    for c in entries
        .iter()
        .flat_map(|e| e.split(','))
        .filter_map(Candidate::parse)
    {
        if !out.contains(&c) {
            out.push(c);
        }
    }
    out
}

fn exhausted_path() -> PathBuf {
    crate::config::state_dir().join("exhausted.json")
}

fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Modelo → hasta cuándo (segundos desde 1970) está agotado. Solo los vigentes.
pub fn exhausted() -> serde_json::Map<String, Value> {
    let all: Value = std::fs::read_to_string(exhausted_path())
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    let now = now();
    all.as_object()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|(_, until)| until.as_f64().is_some_and(|u| u > now))
        .collect()
}

fn save(map: serde_json::Map<String, Value>) {
    let path = exhausted_path();
    let _ = std::fs::create_dir_all(path.parent().unwrap());
    // Se escribe aparte y se renombra: otro proceso puede estar leyéndolo.
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    if std::fs::write(&tmp, Value::Object(map).to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

pub fn mark_exhausted(c: &Candidate, cooldown_minutes: f64) {
    let mut map = exhausted();
    map.insert(c.key(), json!(now() + cooldown_minutes * 60.0));
    save(map);
}

/// Ha respondido bien: si estaba marcado, deja de estarlo (el límite se renovó antes). Devuelve si lo estaba.
pub fn mark_working(c: &Candidate) -> bool {
    let mut map = exhausted();
    let was = map.remove(&c.key()).is_some();
    if was {
        save(map);
    }
    was
}

/// Quita los agotados; si lo están todos, se vuelven a probar todos.
pub fn available(chain: Vec<Candidate>) -> Vec<Candidate> {
    let map = exhausted();
    let free: Vec<Candidate> = chain
        .iter()
        .filter(|c| !map.contains_key(&c.key()))
        .cloned()
        .collect();
    if free.is_empty() { chain } else { free }
}

/// Si un error es de límite de uso o cuota (se arregla cambiando de modelo) y no otro fallo.
pub fn is_limit(error: &str) -> bool {
    let error = error.to_lowercase();
    [
        "usage limit",
        "usage_limit",
        "rate limit",
        "rate_limit",
        "hit your limit",
        "limit reached",
        "session limit",
        "weekly limit",
        "quota",
        "resource_exhausted",
        "resource exhausted",
        "too many requests",
        "status 429",
        // Antigravity: cuota del modelo, créditos, saldo y capacidad del modelo.
        "exhausted your",
        "out of credits",
        "prepaid balance is insufficient",
        "capacity on this model",
    ]
    .iter()
    .any(|p| error.contains(p))
}

/// Si un error es de que falta iniciar sesión (o ha caducado, o la clave no vale) en ese programa: no se
/// arregla esperando, lo tiene que reparar el usuario.
pub fn is_auth(error: &str) -> bool {
    let error = error.to_lowercase();
    if is_limit(&error) {
        return false;
    }
    [
        "auth_required",
        "authentication_failed",
        "authentication_error",
        "authentication required",
        "authentication token",
        "not logged in",
        "not authenticated",
        "please run /login",
        "codex login",
        "no active credentials",
        "oauth token has expired",
        "oauth token revoked",
        "refresh token",
        "token_expired",
        "invalid api key",
        "invalid x-api-key",
        "invalid authentication credentials",
        "missing bearer",
        "401 unauthorized",
        "status 401",
        "unauthenticated",
        "please sign in",
        "please log in",
        "falta la clave de api",
    ]
    .iter()
    .any(|p| error.contains(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn la_cadena_respeta_el_orden_y_no_repite() {
        let c = chain(&[
            "codex-api, claude:haiku".into(),
            "claude:haiku".into(),
            "opencode:openrouter/x:free".into(),
            "nada".into(),
        ]);
        let names: Vec<String> = c.iter().map(Candidate::name).collect();
        assert_eq!(
            names,
            ["Codex", "Claude haiku", "OpenCode openrouter/x:free"]
        );
        assert!(c[0].api() && c[0].program() == "codex");
    }

    #[test]
    fn agotado_se_salta_y_vuelve_al_responder() {
        crate::config::test_state_dir();
        let a = Candidate::parse("opencode:a").unwrap();
        let b = Candidate::parse("opencode:b").unwrap();
        mark_exhausted(&a, 30.0);
        assert_eq!(available(vec![a.clone(), b.clone()]), [b.clone()]);
        assert_eq!(
            available(vec![a.clone()]),
            [a.clone()],
            "si todos lo están, se prueban igual"
        );
        assert!(mark_working(&a));
        assert!(!mark_working(&a));
        assert_eq!(available(vec![a.clone(), b]).len(), 2);
    }

    #[test]
    fn distingue_los_limites_de_otros_errores() {
        assert!(is_limit("You've hit your limit · resets 7pm"));
        assert!(is_limit(
            "Individual quota reached. Please upgrade your subscription"
        ));
        assert!(is_limit("429 RESOURCE_EXHAUSTED"));
        assert!(!is_limit("connection refused"));
    }

    #[test]
    fn distingue_la_falta_de_sesion() {
        assert!(is_auth("authentication_failed: Not logged in · Please run /login"));
        assert!(is_auth("Not logged in. Run `codex login` or set CODEX_API_KEY."));
        assert!(is_auth("unexpected status 401 Unauthorized: Missing bearer or basic authentication"));
        assert!(!is_auth("You've hit your limit · resets 7pm") && !is_auth("connection refused"));
    }
}
