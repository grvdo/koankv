//! Motor clave-valor thread-safe: estado vivo en
//! `Arc<RwLock<HashMap<Vec<u8>, Vec<u8>>>>` + persistencia WAL.
//!
//! Reglas de oro (ver `SPEC.md` §5 y §8):
//! * **WAL-first**: si el append al disco falla, el mapa en memoria no se muta.
//! * **Orden de candados siempre `wal` (Mutex) → `map` (RwLock)**; los lectores
//!   solo toman `map.read`, así que no existe posibilidad de deadlock.
//! * `open()` recupera el prefijo válido del WAL y sana (trunca) la cola dañada.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use crate::wal::{self, Entry, Record, WalWriter};

/// Errores del motor.
#[derive(Debug)]
pub enum KvError {
    /// Error de E/S subyacente (disco, permisos, archivo ausente…).
    Io(std::io::Error),
    /// Otro hilo paniqueó mientras sostenía el candado indicado.
    LockPoisoned(&'static str),
    /// La clave está vacía.
    KeyEmpty,
    /// La clave excede [`wal::MAX_KEY_LEN`].
    KeyTooLarge { len: usize, max: usize },
    /// El valor excede [`wal::MAX_VALUE_LEN`].
    ValueTooLarge { len: usize, max: usize },
}

impl fmt::Display for KvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            KvError::Io(e) => write!(f, "error de E/S: {e}"),
            KvError::LockPoisoned(what) => write!(
                f,
                "candado envenenado ({what}): otro hilo paniqueó mientras lo sostenía"
            ),
            KvError::KeyEmpty => write!(f, "la clave no puede estar vacía"),
            KvError::KeyTooLarge { len, max } => {
                write!(f, "clave demasiado grande ({len} > {max} bytes)")
            }
            KvError::ValueTooLarge { len, max } => {
                write!(f, "valor demasiado grande ({len} > {max} bytes)")
            }
        }
    }
}

impl std::error::Error for KvError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            KvError::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for KvError {
    fn from(e: std::io::Error) -> Self {
        KvError::Io(e)
    }
}

/// Estadísticas del motor.
#[derive(Debug, Clone, Default)]
pub struct Stats {
    /// Claves vivas.
    pub keys: usize,
    /// Tamaño actual del archivo WAL en bytes.
    pub wal_bytes: u64,
    /// Ruta del archivo WAL.
    pub wal_path: PathBuf,
    /// Registros SET añadidos por esta instancia.
    pub sets_appended: u64,
    /// Registros DELETE aplicados por esta instancia.
    pub deletes_appended: u64,
    /// Registros reproducidos del WAL al abrir.
    pub records_replayed: u64,
    /// Bytes sanados (truncados) al abrir por cola dañada.
    pub truncated_bytes: u64,
    /// Compactaciones ejecutadas por esta instancia.
    pub compactions: u64,
    /// Bytes de registros escritos por esta instancia (acumula entre compactaciones).
    pub bytes_appended: u64,
    /// Si los appends fuerzan fsync.
    pub sync_writes: bool,
}

/// Reporte de una compactación.
#[derive(Debug, Clone, Copy, Default)]
pub struct CompactionReport {
    /// Claves vivas reescritas.
    pub keys: usize,
    /// Tamaño del WAL antes de compactar.
    pub bytes_before: u64,
    /// Tamaño del WAL después de compactar.
    pub bytes_after: u64,
}

/// Estado vivo compartido: `Arc<RwLock<HashMap<Vec<u8>, Vec<u8>>>>`
/// (lectores concurrentes, escritor exclusivo).
type SharedMap = Arc<RwLock<HashMap<Vec<u8>, Vec<u8>>>>;

/// Almacén clave-valor embebido y thread-safe con persistencia WAL.
pub struct KvStore {
    dir: PathBuf,
    wal_path: PathBuf,
    map: SharedMap,
    wal: Mutex<WalWriter>,
    sync_writes: AtomicBool,
    stat_sets: AtomicU64,
    stat_dels: AtomicU64,
    stat_compactions: AtomicU64,
    stat_replayed: AtomicU64,
    stat_truncated: AtomicU64,
}

impl KvStore {
    /// Abre (o crea) un store en el directorio `dir`.
    ///
    /// Recupera el estado desde `<dir>/kv-rs.wal` validando cada registro con
    /// CRC-32 y sana la cola dañada truncando en el último registro válido.
    pub fn open(dir: &Path) -> Result<Self, KvError> {
        std::fs::create_dir_all(dir)?;
        let wal_path = dir.join(wal::WAL_FILE_NAME);
        let bak_path = wal::sibling(&wal_path, ".bak");
        let tmp_path = wal::sibling(&wal_path, ".tmp");

        if !wal_path.exists() && bak_path.exists() {
            std::fs::rename(&bak_path, &wal_path)?;
        }
        if tmp_path.exists() {
            let _ = std::fs::remove_file(&tmp_path); // snapshot huérfano: se descarta
        }
        if wal_path.exists() && bak_path.exists() {
            let _ = std::fs::remove_file(&bak_path); // .bak obsoleto tras el swap
        }

        let bytes = if wal_path.exists() {
            std::fs::read(&wal_path)?
        } else {
            Vec::new()
        };
        let recovery = wal::recover(&bytes);
        let mut map = HashMap::new();
        for record in &recovery.records {
            match record.op {
                wal::OP_SET => {
                    map.insert(record.key.clone(), record.value.clone());
                }
                wal::OP_DELETE => {
                    map.remove(&record.key);
                }
                _ => unreachable!("el decodificador valida el código de operación"),
            }
        }

        if recovery.truncated_bytes > 0 {
            wal::truncate_file(&wal_path, recovery.valid_len)?;
        }

        let writer = WalWriter::open(&wal_path)?;
        let map: SharedMap = Arc::new(RwLock::new(map));
        Ok(KvStore {
            dir: dir.to_path_buf(),
            wal_path,
            map,
            wal: Mutex::new(writer),
            sync_writes: AtomicBool::new(true),
            stat_sets: AtomicU64::new(0),
            stat_dels: AtomicU64::new(0),
            stat_compactions: AtomicU64::new(0),
            stat_replayed: AtomicU64::new(recovery.records.len() as u64),
            stat_truncated: AtomicU64::new(recovery.truncated_bytes),
        })
    }

    /// Directorio de datos.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Ruta del archivo WAL.
    pub fn wal_path(&self) -> &Path {
        &self.wal_path
    }

    /// Activa/desactiva el fsync por escritura (por defecto activado).
    pub fn set_sync_writes(&self, on: bool) {
        self.sync_writes.store(on, Ordering::Relaxed);
    }

    /// Indica si los appends fuerzan fsync.
    pub fn sync_writes(&self) -> bool {
        self.sync_writes.load(Ordering::Relaxed)
    }

    /// Inserta o sobrescribe `key` con `value` (semántica last-writer-wins).
    pub fn set(&self, key: &[u8], value: &[u8]) -> Result<(), KvError> {
        self.validate(key, Some(value))?;
        let record = Record::set(key.to_vec(), value.to_vec(), now_ms());
        // Orden de candados: wal → map (SPEC §8).
        let mut writer = self.wal.lock().map_err(|_| poisoned("wal"))?;
        let mut map = self.map.write().map_err(|_| poisoned("map"))?;
        // WAL-first: si el disco falla, el mapa no se muta.
        writer.append(&record, self.sync_writes.load(Ordering::Relaxed))?;
        map.insert(record.key, record.value);
        self.stat_sets.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Lee `key`; `Ok(None)` si no existe. Nunca toca disco.
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, KvError> {
        Ok(self
            .map
            .read()
            .map_err(|_| poisoned("map"))?
            .get(key)
            .cloned())
    }

    /// Elimina `key`; devuelve `false` si no existía (no-op, sin registro WAL).
    pub fn delete(&self, key: &[u8]) -> Result<bool, KvError> {
        self.validate(key, None)?;
        // Orden de candados: wal → map (SPEC §8).
        let mut writer = self.wal.lock().map_err(|_| poisoned("wal"))?;
        let mut map = self.map.write().map_err(|_| poisoned("map"))?;
        if !map.contains_key(key) {
            return Ok(false);
        }
        let record = Record::delete(key.to_vec(), now_ms());
        writer.append(&record, self.sync_writes.load(Ordering::Relaxed))?;
        map.remove(key);
        self.stat_dels.fetch_add(1, Ordering::Relaxed);
        Ok(true)
    }

    /// Número de claves vivas.
    pub fn len(&self) -> Result<usize, KvError> {
        Ok(self.map.read().map_err(|_| poisoned("map"))?.len())
    }

    /// `true` si no hay claves vivas.
    pub fn is_empty(&self) -> Result<bool, KvError> {
        Ok(self.len()? == 0)
    }

    /// Snapshot ordenado por clave de todas las parejas vivas.
    pub fn iter(&self) -> Result<Vec<Entry>, KvError> {
        let map = self.map.read().map_err(|_| poisoned("map"))?;
        let mut pairs: Vec<_> = map.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        pairs.sort();
        Ok(pairs)
    }

    /// Compacta el WAL: reescribe solo las entradas vivas a un archivo nuevo
    /// con renames atómicos y crash-safe (SPEC §7.1).
    pub fn compact(&self) -> Result<CompactionReport, KvError> {
        let mut writer = self.wal.lock().map_err(|_| poisoned("wal"))?;
        let bytes_before = writer.size()?;
        let entries: Vec<Entry> = {
            let map = self.map.read().map_err(|_| poisoned("map"))?;
            map.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
        };

        let tmp_path = wal::sibling(&self.wal_path, ".tmp");
        let bak_path = wal::sibling(&self.wal_path, ".bak");
        let bytes_after = wal::write_snapshot(&tmp_path, &entries, now_ms())?;

        if let Err(error) = writer.close() {
            let reopen = writer.reopen();
            return match reopen {
                Ok(()) => Err(error.into()),
                Err(reopen_error) => Err(std::io::Error::new(
                    reopen_error.kind(),
                    format!("could not sync WAL before compaction: {error}; reopen failed: {reopen_error}"),
                ).into()),
            };
        }

        let had_wal = self.wal_path.exists();
        let mut original_moved = false;
        let swap = (|| -> std::io::Result<()> {
            if had_wal {
                std::fs::rename(&self.wal_path, &bak_path)?;
                original_moved = true;
            }
            std::fs::rename(&tmp_path, &self.wal_path)?;
            writer.reopen()?;
            Ok(())
        })();

        if let Err(error) = swap {
            let _ = writer.close();
            let rollback = if original_moved {
                (|| -> std::io::Result<()> {
                    if self.wal_path.exists() {
                        std::fs::remove_file(&self.wal_path)?;
                    }
                    std::fs::rename(&bak_path, &self.wal_path)
                })()
            } else {
                Ok(())
            };

            if rollback.is_ok() {
                if let Err(reopen_error) = writer.reopen() {
                    return Err(std::io::Error::new(
                        reopen_error.kind(),
                        format!("compaction failed: {error}; restoring the WAL succeeded but reopening failed: {reopen_error}"),
                    ).into());
                }
                let _ = std::fs::remove_file(&tmp_path);
                return Err(error.into());
            }

            if self.wal_path.exists() {
                if let Err(reopen_error) = writer.reopen() {
                    return Err(std::io::Error::new(
                        reopen_error.kind(),
                        format!("compaction failed: {error}; rollback failed: {}; reopening failed: {reopen_error}", rollback.unwrap_err()),
                    ).into());
                }
            }
            return Err(std::io::Error::new(
                error.kind(),
                format!("compaction failed: {error}; rollback failed: {}", rollback.unwrap_err()),
            ).into());
        }

        let _ = std::fs::remove_file(&bak_path);

        self.stat_compactions.fetch_add(1, Ordering::Relaxed);
        Ok(CompactionReport {
            keys: entries.len(),
            bytes_before,
            bytes_after,
        })
    }

    /// Estadísticas actuales.
    pub fn stats(&self) -> Result<Stats, KvError> {
        let (wal_bytes, bytes_appended) = {
            let writer = self.wal.lock().map_err(|_| poisoned("wal"))?;
            (writer.size()?, writer.bytes_appended)
        };
        Ok(Stats {
            keys: self.len()?,
            wal_bytes,
            wal_path: self.wal_path.clone(),
            sets_appended: self.stat_sets.load(Ordering::Relaxed),
            deletes_appended: self.stat_dels.load(Ordering::Relaxed),
            records_replayed: self.stat_replayed.load(Ordering::Relaxed),
            truncated_bytes: self.stat_truncated.load(Ordering::Relaxed),
            compactions: self.stat_compactions.load(Ordering::Relaxed),
            bytes_appended,
            sync_writes: self.sync_writes.load(Ordering::Relaxed),
        })
    }

    /// Estadísticas en texto `clave=valor` (contrato CLI↔Python,.
    pub fn stats_text(&self) -> Result<String, KvError> {
        let s = self.stats()?;
        Ok(format!(
            "keys={}\nwal_bytes={}\nwal_path={}\nsets={}\ndeletes={}\nreplayed={}\n\
             truncated_bytes={}\ncompactions={}\nbytes_appended={}\nsync_writes={}\n",
            s.keys,
            s.wal_bytes,
            s.wal_path.display(),
            s.sets_appended,
            s.deletes_appended,
            s.records_replayed,
            s.truncated_bytes,
            s.compactions,
            s.bytes_appended,
            if s.sync_writes { "true" } else { "false" },
        ))
    }

    /// Valida clave (y opcionalmente valor) contra los límites del formato.
    fn validate(&self, key: &[u8], value: Option<&[u8]>) -> Result<(), KvError> {
        if key.is_empty() {
            return Err(KvError::KeyEmpty);
        }
        if key.len() > wal::MAX_KEY_LEN {
            return Err(KvError::KeyTooLarge {
                len: key.len(),
                max: wal::MAX_KEY_LEN,
            });
        }
        if let Some(v) = value {
            if v.len() > wal::MAX_VALUE_LEN {
                return Err(KvError::ValueTooLarge {
                    len: v.len(),
                    max: wal::MAX_VALUE_LEN,
                });
            }
        }
        Ok(())
    }
}

/// Helper para mapear envenenamiento de candados a `KvError`.
fn poisoned(what: &'static str) -> KvError {
    KvError::LockPoisoned(what)
}

/// Milisegundos Unix actuales (0 si el reloj del sistema está antes de la época).
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// Directorio temporal único (los tests no usan dependencias externas).
    fn tmp_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("kv-rs-unit-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn ciclo_basico_en_memoria() {
        let store = KvStore::open(&tmp_dir("engine")).unwrap();
        assert_eq!(store.len().unwrap(), 0);
        store.set(b"k1", b"v1").unwrap();
        store.set(b"k2", b"v2").unwrap();
        assert_eq!(store.get(b"k1").unwrap().as_deref(), Some(&b"v1"[..]));
        store.set(b"k1", b"v1b").unwrap();
        assert_eq!(store.get(b"k1").unwrap().as_deref(), Some(&b"v1b"[..]));
        assert!(store.delete(b"k2").unwrap());
        assert!(!store.delete(b"k2").unwrap());
        assert_eq!(store.len().unwrap(), 1);

        let stats = store.stats().unwrap();
        assert_eq!(stats.keys, 1);
        assert_eq!(stats.sets_appended, 3);
        assert_eq!(stats.deletes_appended, 1);
        assert!(stats.wal_bytes > 0);
    }

    #[test]
    fn snapshot_ordenado() {
        let store = KvStore::open(&tmp_dir("engine-iter")).unwrap();
        for k in ["c", "a", "b"] {
            store.set(k.as_bytes(), k.as_bytes()).unwrap();
        }
        let snapshot = store.iter().unwrap();
        let keys: Vec<&[u8]> = snapshot.iter().map(|(k, _)| k.as_slice()).collect();
        assert_eq!(keys, vec![&b"a"[..], &b"b"[..], &b"c"[..]]);
    }

    #[test]
    fn rechaza_entradas_invalidas() {
        let store = KvStore::open(&tmp_dir("engine-limits")).unwrap();
        assert!(matches!(store.set(b"", b"x"), Err(KvError::KeyEmpty)));
        let key = vec![0u8; wal::MAX_KEY_LEN + 1];
        assert!(matches!(
            store.set(&key, b"x"),
            Err(KvError::KeyTooLarge { .. })
        ));
        let value = vec![0u8; wal::MAX_VALUE_LEN + 1];
        assert!(matches!(
            store.set(b"k", &value),
            Err(KvError::ValueTooLarge { .. })
        ));
        assert!(matches!(store.delete(b""), Err(KvError::KeyEmpty)));
    }

    #[test]
    fn persiste_tras_reapertura() {
        let dir = tmp_dir("engine-persist");
        {
            let store = KvStore::open(&dir).unwrap();
            store.set(b"alpha", b"uno").unwrap();
            store.set(b"beta", b"dos").unwrap();
        }
        let store = KvStore::open(&dir).unwrap();
        assert_eq!(store.len().unwrap(), 2);
        assert_eq!(store.get(b"alpha").unwrap().as_deref(), Some(&b"uno"[..]));
        let stats = store.stats().unwrap();
        assert_eq!(stats.records_replayed, 2);
        assert_eq!(stats.truncated_bytes, 0);
    }

    #[test]
    fn compacta_y_reduce() {
        let dir = tmp_dir("engine-compact");
        let store = KvStore::open(&dir).unwrap();
        for i in 0..20u32 {
            store
                .set(format!("k{i}").as_bytes(), b"x".as_slice())
                .unwrap();
        }
        for i in 0..20u32 {
            store
                .set(format!("k{i}").as_bytes(), b"y".as_slice())
                .unwrap();
        }
        let report = store.compact().unwrap();
        assert_eq!(report.keys, 20);
        assert!(report.bytes_after < report.bytes_before);
        assert_eq!(store.len().unwrap(), 20);
        assert_eq!(store.get(b"k7").unwrap().as_deref(), Some(&b"y"[..]));

        drop(store);
        let store = KvStore::open(&dir).unwrap();
        assert_eq!(store.len().unwrap(), 20);
        assert_eq!(store.get(b"k7").unwrap().as_deref(), Some(&b"y"[..]));
    }
}
