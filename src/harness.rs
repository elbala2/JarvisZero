//! El arnés de un agente (`[harness]` en la configuración): ajusta, encima de la política común
//! ([`crate::policy`]), qué herramientas se permiten, se preguntan o se deniegan.
//!
//! ```toml
//! [harness]
//! profile = "estandar"        # estandar | solo_lectura | estricto | autonomo
//! allow = ["Bash(cargo *)"]   # se permiten sin preguntar
//! ask = ["Write(*.toml)"]     # se preguntan siempre (no vale una aprobación reciente)
//! deny = ["notion__*"]        # se deniegan
//! ```
//!
//! Perfiles:
//! - `estandar`: la política común tal cual.
//! - `solo_lectura`: solo herramientas de lectura y órdenes que no cambian nada (`ls`, `cat`, `git
//!   status`…); lo demás, incluidos los conectores que cambian algo, se deniega.
//! - `estricto`: todo lo que no sea leer se pregunta, también editar dentro de la carpeta de trabajo.
//! - `autonomo`: lo arriesgado pero no brusco se permite sin preguntar; lo brusco y lo protegido se
//!   siguen preguntando y lo catastrófico se sigue denegando.
//!
//! Reglas: `Herramienta` o `Herramienta(patrón)` con `*` como comodín. El patrón se compara con la orden
//! (`Bash`), la ruta (`Write`, `Edit`…) o los argumentos; los conectores se nombran
//! `<conector>__<herramienta>` (`notion__*`). Orden: `deny`, luego `ask`, luego `allow`. Ninguna regla
//! permite lo catastrófico ni tocar sin preguntar lo protegido (la configuración de los programas).

use crate::policy::{CONNECTOR_TOOL, Call, Decision, Scope};
use serde_json::Value;

pub const PROFILES: &[&str] = &["estandar", "solo_lectura", "estricto", "autonomo"];

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Harness {
    pub profile: String,
    pub allow: Vec<String>,
    pub ask: Vec<String>,
    pub deny: Vec<String>,
}

const READ_TOOLS: &[&str] = &[
    "Read",
    "Glob",
    "Grep",
    "LS",
    "WebSearch",
    "WebFetch",
    "TodoWrite",
    "NotebookRead",
    "BashOutput",
    "ToolSearch",
    "Skill",
];
const EDIT_TOOLS: &[&str] = &["Write", "Edit", "MultiEdit", "NotebookEdit"];

/// Órdenes que solo leen (para `solo_lectura`).
const READ_COMMANDS: &[&str] = &[
    "ls", "cat", "head", "tail", "grep", "rg", "find", "wc", "pwd", "echo", "date", "which", "file",
    "stat", "du", "df", "tree", "less", "sort", "uniq", "cut", "jq", "env", "whoami", "uname",
];
const READ_GIT: &[&str] = &["status", "log", "diff", "show", "branch", "remote", "blame"];

impl Harness {
    pub fn from_table(t: &toml::Table) -> Harness {
        let list = |k: &str| -> Vec<String> {
            match t.get(k) {
                Some(toml::Value::Array(a)) => a
                    .iter()
                    .filter_map(|v| v.as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect(),
                Some(toml::Value::String(s)) => s
                    .split(',')
                    .map(|x| x.trim().to_string())
                    .filter(|x| !x.is_empty())
                    .collect(),
                _ => Vec::new(),
            }
        };
        let profile = t
            .get("profile")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_lowercase())
            .filter(|s| PROFILES.contains(&s.as_str()))
            .unwrap_or_default();
        Harness {
            profile,
            allow: list("allow"),
            ask: list("ask"),
            deny: list("deny"),
        }
    }

    pub fn is_standard(&self) -> bool {
        matches!(self.profile.as_str(), "" | "estandar")
            && self.allow.is_empty()
            && self.ask.is_empty()
            && self.deny.is_empty()
    }

    /// Lo que decide el arnés a partir de lo que ha decidido la política común (`base`).
    pub fn adjust(&self, call: &Call, scope: &Scope, base: Decision) -> Decision {
        if self.is_standard() {
            return base;
        }
        // Lo catastrófico no lo cambia nadie.
        if matches!(base, Decision::Deny(_)) {
            return base;
        }
        let (name, subject) = describe(call);
        let hit = |rules: &[String]| rules.iter().any(|r| rule_matches(r, &name, &subject));
        if hit(&self.deny) {
            return Decision::Deny(format!(
                "El arnés de este agente no permite «{name}». No lo intentes de otra forma."
            ));
        }
        if hit(&self.ask) {
            return ask(call, &name, &subject, base, true);
        }
        if hit(&self.allow) && !protected(call, scope) {
            return Decision::Allow;
        }
        match self.profile.as_str() {
            "solo_lectura" => {
                if read_only(call) {
                    base
                } else {
                    Decision::Deny(
                        "Este agente es de solo lectura: no puede cambiar nada. Explica al usuario qué habría que hacer."
                            .into(),
                    )
                }
            }
            "estricto" => match base {
                Decision::Allow if !READ_TOOLS.contains(&call.tool.as_str()) && !read_only(call) => {
                    ask(call, &name, &subject, base, true)
                }
                other => other,
            },
            "autonomo" => match base {
                Decision::Ask { abrupt: false, .. } if !protected(call, scope) => Decision::Allow,
                other => other,
            },
            _ => base,
        }
    }
}

fn ask(call: &Call, name: &str, subject: &str, base: Decision, abrupt: bool) -> Decision {
    match base {
        Decision::Ask {
            question, detail, ..
        } => Decision::Ask {
            question,
            detail,
            abrupt,
        },
        _ => Decision::Ask {
            question: if call.tool == "Bash" {
                "Necesito permiso para ejecutar una orden".into()
            } else {
                format!("Necesito permiso para usar {name}")
            },
            detail: subject.chars().take(400).collect(),
            abrupt,
        },
    }
}

/// (nombre, sujeto) con que se comparan las reglas.
fn describe(call: &Call) -> (String, String) {
    let i = &call.input;
    if call.tool == CONNECTOR_TOOL {
        let c = i["connector"].as_str().unwrap_or("conector");
        let t = i["tool"].as_str().unwrap_or("");
        return (format!("{c}__{t}"), i["arguments"].to_string());
    }
    let subject = match call.tool.as_str() {
        "Bash" => i["command"].as_str().unwrap_or("").to_string(),
        t if EDIT_TOOLS.contains(&t) || t == "Read" => ["file_path", "notebook_path", "path"]
            .iter()
            .find_map(|k| i[*k].as_str())
            .unwrap_or("")
            .to_string(),
        _ => match i {
            Value::Null => String::new(),
            v => v.to_string(),
        },
    };
    (call.tool.clone(), subject)
}

fn protected(call: &Call, scope: &Scope) -> bool {
    if !EDIT_TOOLS.contains(&call.tool.as_str()) {
        return false;
    }
    let raw = ["file_path", "notebook_path"]
        .iter()
        .find_map(|k| call.input[*k].as_str())
        .unwrap_or("");
    let path = crate::policy::realpath(&scope.workspace, raw);
    scope.protected.iter().any(|q| path.starts_with(q))
}

/// ¿Solo lee? Herramientas de lectura, conectores que no cambian nada y órdenes de lectura.
fn read_only(call: &Call) -> bool {
    let tool = call.tool.as_str();
    if READ_TOOLS.contains(&tool) || tool.starts_with("mcp__") {
        return true;
    }
    // Los conectores solo llegan aquí cuando cambian algo (los de lectura los deja pasar el puente).
    if tool != "Bash" {
        return false;
    }
    let command = call.input["command"].as_str().unwrap_or("");
    if command.contains('>') || command.contains('`') || command.contains("$(") {
        return false;
    }
    command
        .split(['|', ';', '&'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .all(|segment| {
            let mut words = segment.split_whitespace();
            match words.next() {
                Some("git") => words.next().is_some_and(|w| READ_GIT.contains(&w)),
                Some("find") => !segment.contains("-delete") && !segment.contains("-exec"),
                Some(w) => READ_COMMANDS.contains(&w),
                None => true,
            }
        })
}

/// `Herramienta` o `Herramienta(patrón)`.
pub fn rule_matches(rule: &str, name: &str, subject: &str) -> bool {
    let rule = rule.trim();
    match rule.split_once('(') {
        Some((tool, rest)) if rest.ends_with(')') => {
            glob(tool.trim(), name) && glob(&rest[..rest.len() - 1], subject)
        }
        _ => glob(rule, name),
    }
}

/// Comodín `*` (cualquier cosa, también nada). Sin distinguir mayúsculas.
pub fn glob(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_lowercase().chars().collect();
    let t: Vec<char> = text.to_lowercase().chars().collect();
    let (mut pi, mut ti, mut star, mut mark) = (0, 0, None, 0);
    while ti < t.len() {
        if pi < p.len() && p[pi] != '*' && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|c| *c == '*')
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::Path;

    fn call(tool: &str, input: Value) -> Call {
        Call {
            tool: tool.into(),
            input,
        }
    }

    fn decide(h: &Harness, c: &Call) -> Decision {
        let scope = Scope::new(Path::new("/tmp"));
        h.adjust(c, &scope, crate::policy::classify(c, &scope, false))
    }

    #[test]
    fn comodines() {
        assert!(glob("git *", "git push origin"));
        assert!(glob("*.toml", "/a/b/config.toml"));
        assert!(!glob("*.toml", "/a/b/config.json"));
        assert!(glob("*", ""));
        assert!(rule_matches("Bash(cargo *)", "Bash", "cargo build"));
        assert!(!rule_matches("Bash(cargo *)", "Bash", "rm -r x"));
        assert!(rule_matches("notion__*", "notion__create_page", "{}"));
    }

    #[test]
    fn perfiles_y_reglas() {
        let std = Harness::default();
        let ls = call("Bash", json!({"command": "ls -la"}));
        let rm = call("Bash", json!({"command": "rm notas.txt"}));
        let write = call("Write", json!({"file_path": "/tmp/x.txt"}));
        assert_eq!(decide(&std, &ls), Decision::Allow);

        let ro = Harness {
            profile: "solo_lectura".into(),
            ..Default::default()
        };
        assert_eq!(decide(&ro, &ls), Decision::Allow);
        assert!(matches!(decide(&ro, &write), Decision::Deny(_)));
        assert!(matches!(decide(&ro, &rm), Decision::Deny(_)));
        assert!(matches!(
            decide(&ro, &call("Bash", json!({"command": "ls > lista"}))),
            Decision::Deny(_)
        ));

        let strict = Harness {
            profile: "estricto".into(),
            ..Default::default()
        };
        assert!(matches!(decide(&strict, &write), Decision::Ask { abrupt: true, .. }));
        assert_eq!(decide(&strict, &ls), Decision::Allow);

        let auto = Harness {
            profile: "autonomo".into(),
            ..Default::default()
        };
        assert_eq!(
            decide(&auto, &call("Bash", json!({"command": "git commit -m x"}))),
            Decision::Allow
        );
        assert!(matches!(decide(&auto, &rm), Decision::Ask { .. }), "lo brusco se pregunta");
        assert!(matches!(
            decide(&auto, &call("Bash", json!({"command": "rm -rf /"}))),
            Decision::Deny(_)
        ));

        let rules = Harness {
            allow: vec!["Bash(rm notas.txt)".into()],
            deny: vec!["Bash(curl *)".into()],
            ..Default::default()
        };
        assert_eq!(decide(&rules, &rm), Decision::Allow);
        assert!(matches!(
            decide(&rules, &call("Bash", json!({"command": "curl https://x"}))),
            Decision::Deny(_)
        ));
        let home_claude = crate::config::home().join(".claude/settings.json");
        let protected_write = call("Write", json!({"file_path": home_claude.to_string_lossy()}));
        let everything = Harness {
            allow: vec!["*".into()],
            ..Default::default()
        };
        assert!(
            matches!(decide(&everything, &protected_write), Decision::Ask { .. }),
            "lo protegido siempre se pregunta"
        );
    }
}
