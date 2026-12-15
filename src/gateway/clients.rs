//! Los clientes conectados a este gateway (todos del mismo usuario) y desde cuál está hablando, para
//! que una confirmación salga donde está el usuario y no solo en la conexión que encargó la tarea.

use super::session::Conn;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct State {
    /// Cuenta las órdenes y las conexiones: un número mayor es más reciente.
    seq: u64,
    live: Vec<(u64, Arc<Conn>)>,
    /// La última orden de cada dispositivo. Es del dispositivo y no de la conexión: el móvil que se
    /// reconecta sigue siendo el que usaba el usuario.
    active: HashMap<String, u64>,
}

#[derive(Default)]
pub struct Clients(Mutex<State>);

impl Clients {
    pub fn add(&self, conn: &Arc<Conn>) {
        let mut s = self.0.lock().unwrap();
        s.seq += 1;
        let n = s.seq;
        s.live.push((n, conn.clone()));
    }

    pub fn remove(&self, conn: &Arc<Conn>) {
        self.0
            .lock()
            .unwrap()
            .live
            .retain(|(_, c)| !Arc::ptr_eq(c, conn));
    }

    /// El usuario acaba de dar una orden desde este dispositivo.
    pub fn touch(&self, device: &str) {
        let mut s = self.0.lock().unwrap();
        s.seq += 1;
        let n = s.seq;
        s.active.insert(device.to_string(), n);
    }

    /// A quién preguntar: de los que pueden enseñar la pregunta ahora, el del dispositivo desde el que
    /// el usuario habló por última vez; a igualdad, el que hizo la petición y luego el más reciente.
    pub fn target(&self, origin: &Arc<Conn>) -> Option<Arc<Conn>> {
        let s = self.0.lock().unwrap();
        s.live
            .iter()
            .map(|(n, c)| (*n, c))
            .chain([(0, origin)])
            .filter(|(_, c)| c.can_ask())
            .max_by_key(|(n, c)| {
                let active = s.active.get(&c.device).copied().unwrap_or(0);
                (active, Arc::ptr_eq(c, origin), *n)
            })
            .map(|(_, c)| c.clone())
    }
}
