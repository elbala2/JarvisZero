//! `jarvis-zero run`: usarlo directamente desde la terminal. Las respuestas salen por la salida
//! estándar; las herramientas, avisos y confirmaciones, por la de error y por la terminal.

use crate::agent::{Agent, Session};
use crate::engine::{Out, Sink, terminate};
use crate::gate::Ask;
use std::io::{BufRead, IsTerminal, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

static PID: AtomicI32 = AtomicI32::new(0);

extern "C" fn on_interrupt(_: libc::c_int) {
    // Solo operaciones seguras en un manejador de señales.
    let pid = PID.load(Ordering::SeqCst);
    if pid > 0 {
        // SAFETY: kill es seguro en un manejador de señales.
        unsafe {
            libc::kill(-pid, libc::SIGTERM);
        }
    }
    // SAFETY: _exit es seguro en un manejador de señales.
    unsafe { libc::_exit(130) };
}

struct TermSink {
    confirm: Duration,
    color: bool,
}

impl TermSink {
    fn paint(&self, code: &str, text: &str) -> String {
        if self.color {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }
}

impl Sink for TermSink {
    fn emit(&self, out: Out) {
        match out {
            Out::Text(t) => {
                println!("{t}\n");
                let _ = std::io::stdout().flush();
            }
            Out::Tool { name, input } => {
                let detail = input["command"]
                    .as_str()
                    .or(input["file_path"].as_str())
                    .unwrap_or("");
                eprintln!("{}", self.paint("2", &format!("· {name} {detail}")));
            }
            Out::Notice(t) => eprintln!("{}", self.paint("33", &format!("» {t}"))),
            Out::Error(e) => eprintln!("{}", self.paint("31", &format!("Error: {e}"))),
            Out::Session(_) => {}
        }
    }

    fn ask(&self, ask: &Ask) -> bool {
        // Se pregunta por la terminal aunque la entrada estándar sea otra cosa.
        let Ok(tty) = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")
        else {
            return false;
        };
        let mut w = &tty;
        let _ = write!(
            w,
            "\n{}\n  {}\n¿Permitir? [s/N] ({} s) ",
            self.paint("1;33", &ask.question),
            ask.detail,
            self.confirm.as_secs()
        );
        let (tx, rx) = mpsc::channel();
        let reader = tty.try_clone();
        std::thread::spawn(move || {
            let Ok(reader) = reader else { return };
            let mut line = String::new();
            let _ = std::io::BufReader::new(reader).read_line(&mut line);
            let _ = tx.send(line);
        });
        match rx.recv_timeout(self.confirm) {
            Ok(answer) => matches!(
                answer.trim().to_lowercase().as_str(),
                "s" | "si" | "sí" | "y" | "yes"
            ),
            Err(_) => {
                let _ = writeln!(w, "\nSin respuesta: no.");
                false
            }
        }
    }
}

pub fn run(args: &[String]) -> i32 {
    let mut cwd: Option<PathBuf> = None;
    let mut models: Vec<String> = Vec::new();
    let mut resume: Option<String> = None;
    let mut words: Vec<String> = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-C" | "--cwd" => cwd = it.next().map(PathBuf::from),
            "-m" | "--models" => models.extend(
                it.next()
                    .map(|m| {
                        m.split(',')
                            .map(|s| s.trim().to_string())
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default(),
            ),
            "-s" | "--session" => resume = it.next().cloned(),
            other => words.push(other.to_string()),
        }
    }
    let cwd = cwd.unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let cwd = std::fs::canonicalize(&cwd).unwrap_or(cwd);
    let mut session = match resume {
        Some(id) => match Session::load(&id) {
            Some(s) => s,
            None => {
                eprintln!("jarvis-zero: no existe la sesión {id}");
                return 2;
            }
        },
        None => Session::new(cwd),
    };
    if !models.is_empty() {
        session.models = models;
    }
    let agent = Agent {
        cfg: crate::config::load(),
    };
    let sink: Arc<dyn Sink> = Arc::new(TermSink {
        confirm: Duration::from_secs(agent.cfg.confirm_seconds),
        color: std::io::stderr().is_terminal(),
    });
    // SAFETY: se instala un manejador que solo usa funciones seguras en señales.
    unsafe {
        libc::signal(
            libc::SIGINT,
            on_interrupt as *const () as libc::sighandler_t,
        );
    }
    let cancelled = AtomicBool::new(false);
    let ask = |text: &str, session: &mut Session| -> bool {
        match agent.prompt(session, text, sink.clone(), &PID, &cancelled) {
            Ok(()) => true,
            Err(e) => {
                sink.emit(Out::Error(e));
                false
            }
        }
    };
    let ok = if words.is_empty() {
        // Conversación: una orden por línea.
        eprintln!(
            "JarvisZero · sesión {} · {} (Ctrl+D para salir)",
            session.id,
            session.cwd.display()
        );
        let stdin = std::io::stdin();
        loop {
            eprint!("› ");
            let mut line = String::new();
            if stdin.lock().read_line(&mut line).unwrap_or(0) == 0 {
                break true;
            }
            if !line.trim().is_empty() {
                ask(line.trim(), &mut session);
            }
        }
    } else {
        let ok = ask(&words.join(" "), &mut session);
        eprintln!(
            "{}",
            format_args!(
                "(sesión {}: jarvis-zero run -s {} …)",
                session.id, session.id
            )
        );
        ok
    };
    terminate(PID.load(Ordering::SeqCst));
    if ok { 0 } else { 1 }
}
