//! Helpers compartidos por los tests de integración (sin dependencias externas).
//!
//! Se compila dentro de cada binario de test; lo que uno no use, no es error.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static SEQ: AtomicU32 = AtomicU32::new(0);

/// Directorio temporal único por llamada: ni colisiones entre tests paralelos
/// ni contaminación entre ejecuciones.
pub fn tmp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "kv-rs-it-{tag}-{}-{seq}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Ruta del WAL dentro de un directorio de datos.
pub fn wal_file(dir: &Path) -> PathBuf {
    dir.join("kv-rs.wal")
}

/// Tamaño en bytes de un archivo existente.
pub fn file_len(path: &Path) -> u64 {
    std::fs::metadata(path).unwrap().len()
}
