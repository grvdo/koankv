//! Write-Ahead Log (WAL) de kv.rs: formato binario, decodificación con
//! verificación de integridad, recuperación y helpers de compactación.
//!
//! Cada registro es little-endian (ver `SPEC.md` §4):
//!
//! ```text
//! [magic 4B "KIP1"][crc32 4B][op 1B][timestamp 8B][klen 4B][vlen 4B][key klen B][value vlen B]
//! ```
//!
//! El CRC cubre desde `op` hasta el final del `value` (todo lo posterior al
//! propio CRC). La recuperación aplica la política *stop-at-first-bad*: al
//! primer registro inválido se detiene el replay y el archivo se trunca en el
//! último offset válido (*tail healing*).

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::crc32;

/// Magic bytes por registro: valida la alineación del decodificador.
pub const MAGIC: [u8; 4] = *b"KIP1";
/// Código de operación SET.
pub const OP_SET: u8 = 0x01;
/// Código de operación DELETE.
pub const OP_DELETE: u8 = 0x02;
/// Tamaño de cabecera fija: magic(4) + crc(4) + op(1) + timestamp(8) + klen(4) + vlen(4).
pub const HEADER_LEN: usize = 4 + 4 + 1 + 8 + 4 + 4;
/// Longitud máxima de clave: 1 MiB.
pub const MAX_KEY_LEN: usize = 1 << 20;
/// Longitud máxima de valor: 16 MiB.
pub const MAX_VALUE_LEN: usize = 16 << 20;
/// Nombre del archivo WAL dentro del directorio de datos.
pub const WAL_FILE_NAME: &str = "kv-rs.wal";

/// Pareja clave-valor viva, tal como circula entre el mapa, el snapshot de
/// compactación y la API pública.
pub type Entry = (Vec<u8>, Vec<u8>);

/// Registro del WAL: SET (con valor) o DELETE (sin valor).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    /// Código de operación ([`OP_SET`] o [`OP_DELETE`]).
    pub op: u8,
    /// Milisegundos Unix de la operación.
    pub timestamp_ms: u64,
    /// Clave (no vacía).
    pub key: Vec<u8>,
    /// Valor (vacío en DELETE).
    pub value: Vec<u8>,
}

impl Record {
    /// Crea un registro SET.
    pub fn set(key: Vec<u8>, value: Vec<u8>, timestamp_ms: u64) -> Self {
        Record {
            op: OP_SET,
            timestamp_ms,
            key,
            value,
        }
    }

    /// Crea un registro DELETE.
    pub fn delete(key: Vec<u8>, timestamp_ms: u64) -> Self {
        Record {
            op: OP_DELETE,
            timestamp_ms,
            key,
            value: Vec::new(),
        }
    }

    /// Tamaño total del registro serializado.
    pub fn encoded_len(&self) -> usize {
        HEADER_LEN + self.key.len() + self.value.len()
    }

    /// Serializa el registro al final de `out` (reutilizable como scratch).
    pub fn encode_into(&self, out: &mut Vec<u8>) {
        let base = out.len();
        out.extend_from_slice(&MAGIC);
        out.extend_from_slice(&[0u8; 4]); // hueco del CRC
        out.push(self.op);
        out.extend_from_slice(&self.timestamp_ms.to_le_bytes());
        out.extend_from_slice(&(self.key.len() as u32).to_le_bytes());
        out.extend_from_slice(&(self.value.len() as u32).to_le_bytes());
        out.extend_from_slice(&self.key);
        out.extend_from_slice(&self.value);
        let crc = crc32::crc32(&out[base + 8..]);
        out[base + 4..base + 8].copy_from_slice(&crc.to_le_bytes());
    }

    /// Serializa a un `Vec` nuevo.
    pub fn encode(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(self.encoded_len());
        self.encode_into(&mut buf);
        buf
    }
}

/// Errores de decodificación. Cualquiera implica daño desde `offset`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeError {
    /// Faltan bytes para completar el registro (escritura cortada a medias).
    UnexpectedEof {
        offset: usize,
        needed: usize,
        available: usize,
    },
    /// Magic bytes inválidos.
    BadMagic { offset: usize },
    /// El CRC almacenado no coincide con el calculado (bytes corruptos).
    CrcMismatch {
        offset: usize,
        stored: u32,
        actual: u32,
    },
    /// Operación desconocida o DELETE con valor no vacío.
    BadOp { offset: usize, op: u8 },
    /// Longitudes imposibles (clave vacía, fuera de límites o desbordadas).
    BadLengths { offset: usize },
}

impl DecodeError {
    /// Offset donde empieza el registro dañado.
    pub fn offset(&self) -> usize {
        match self {
            DecodeError::UnexpectedEof { offset, .. }
            | DecodeError::BadMagic { offset }
            | DecodeError::CrcMismatch { offset, .. }
            | DecodeError::BadOp { offset, .. }
            | DecodeError::BadLengths { offset } => *offset,
        }
    }
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DecodeError::UnexpectedEof { offset, needed, available } => write!(
                f,
                "registro incompleto en offset {offset} (faltan {} de {needed} bytes)",
                needed - available
            ),
            DecodeError::BadMagic { offset } => write!(f, "magic inválido en offset {offset}"),
            DecodeError::CrcMismatch { offset, stored, actual } => write!(
                f,
                "CRC inválido en offset {offset} (almacenado 0x{stored:08X}, calculado 0x{actual:08X})"
            ),
            DecodeError::BadOp { offset, op } => {
                write!(f, "operación desconocida 0x{op:02X} en offset {offset}")
            }
            DecodeError::BadLengths { offset } => {
                write!(f, "longitudes imposibles en offset {offset}")
            }
        }
    }
}

/// Decodificador secuencial sobre un buffer en memoria.
pub struct Decoder<'a> {
    data: &'a [u8],
    offset: usize,
}

impl<'a> Decoder<'a> {
    /// Crea un decodificador sobre el buffer completo del WAL.
    pub fn new(data: &'a [u8]) -> Self {
        Decoder { data, offset: 0 }
    }

    /// Offset del próximo registro (== inicio del daño si `next_record` devolvió `Err`).
    pub fn offset(&self) -> usize {
        self.offset
    }

    /// Decodifica el siguiente registro; `Ok(None)` = EOF limpio.
    ///
    /// (Se llama `next_record` y no `next` para no confundirse con
    /// `Iterator::next`, según clippy::should_implement_trait.)
    pub fn next_record(&mut self) -> Result<Option<Record>, DecodeError> {
        let off = self.offset;
        let rest = &self.data[off..];
        if rest.is_empty() {
            return Ok(None);
        }
        if rest.len() < HEADER_LEN {
            return Err(DecodeError::UnexpectedEof {
                offset: off,
                needed: HEADER_LEN,
                available: rest.len(),
            });
        }
        if rest[..4] != MAGIC {
            return Err(DecodeError::BadMagic { offset: off });
        }
        let stored_crc = u32::from_le_bytes(rest[4..8].try_into().expect("slice de 4 bytes"));
        let op = rest[8];
        let timestamp_ms = u64::from_le_bytes(rest[9..17].try_into().expect("slice de 8 bytes"));
        let klen = u32::from_le_bytes(rest[17..21].try_into().expect("slice de 4 bytes")) as usize;
        let vlen = u32::from_le_bytes(rest[21..25].try_into().expect("slice de 4 bytes")) as usize;
        if klen == 0 || klen > MAX_KEY_LEN || vlen > MAX_VALUE_LEN {
            return Err(DecodeError::BadLengths { offset: off });
        }
        let total = HEADER_LEN
            .checked_add(klen)
            .and_then(|t| t.checked_add(vlen))
            .ok_or(DecodeError::BadLengths { offset: off })?;
        if rest.len() < total {
            return Err(DecodeError::UnexpectedEof {
                offset: off,
                needed: total,
                available: rest.len(),
            });
        }
        let actual_crc = crc32::crc32(&rest[8..total]);
        if actual_crc != stored_crc {
            return Err(DecodeError::CrcMismatch {
                offset: off,
                stored: stored_crc,
                actual: actual_crc,
            });
        }
        if op != OP_SET && op != OP_DELETE {
            return Err(DecodeError::BadOp { offset: off, op });
        }
        if op == OP_DELETE && vlen != 0 {
            return Err(DecodeError::BadOp { offset: off, op });
        }
        let key = rest[HEADER_LEN..HEADER_LEN + klen].to_vec();
        let value = rest[HEADER_LEN + klen..total].to_vec();
        self.offset += total;
        Ok(Some(Record {
            op,
            timestamp_ms,
            key,
            value,
        }))
    }
}

/// Resultado de recuperar un buffer WAL.
#[derive(Debug)]
pub struct Recovery {
    /// Prefijo válido de registros, en orden de archivo.
    pub records: Vec<Record>,
    /// Bytes válidos (los registros anteriores terminan exactamente aquí).
    pub valid_len: u64,
    /// Bytes descartados desde el primer registro dañado.
    pub truncated_bytes: u64,
    /// Causa del descarte (`None` = EOF limpio).
    pub error: Option<DecodeError>,
}

/// Recupera el prefijo válido del WAL (política stop-at-first-bad).
pub fn recover(data: &[u8]) -> Recovery {
    let mut decoder = Decoder::new(data);
    let mut records = Vec::new();
    loop {
        match decoder.next_record() {
            Ok(Some(record)) => records.push(record),
            Ok(None) => {
                return Recovery {
                    records,
                    valid_len: data.len() as u64,
                    truncated_bytes: 0,
                    error: None,
                };
            }
            Err(error) => {
                let valid_len = decoder.offset() as u64;
                let truncated_bytes = data.len() as u64 - valid_len;
                return Recovery {
                    records,
                    valid_len,
                    truncated_bytes,
                    error: Some(error),
                };
            }
        }
    }
}

/// Escritor append-only sobre el archivo WAL.
pub struct WalWriter {
    path: PathBuf,
    handle: Option<File>,
    scratch: Vec<u8>,
    /// Bytes de registros escritos desde la apertura (acumula entre compactaciones).
    pub bytes_appended: u64,
}

fn rollback_append(handle: &File, original_len: u64, cause: io::Error) -> io::Error {
    match handle.set_len(original_len).and_then(|()| handle.sync_all()) {
        Ok(()) => cause,
        Err(rollback) => io::Error::new(
            rollback.kind(),
            format!("append failed: {cause}; WAL rollback failed: {rollback}"),
        ),
    }
}

impl WalWriter {
    /// Abre (o crea) el WAL en modo append.
    pub fn open(path: &Path) -> io::Result<Self> {
        let handle = OpenOptions::new().append(true).create(true).open(path)?;
        Ok(WalWriter {
            path: path.to_path_buf(),
            handle: Some(handle),
            scratch: Vec::new(),
            bytes_appended: 0,
        })
    }

    /// Ruta del archivo WAL.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Tamaño actual del archivo en disco.
    pub fn size(&self) -> io::Result<u64> {
        fs::metadata(&self.path).map(|meta| meta.len())
    }

    /// Añade un registro; con `sync` fuerza `sync_all` antes de retornar.
    pub fn append(&mut self, record: &Record, sync: bool) -> io::Result<()> {
        let handle = self
            .handle
            .as_mut()
            .ok_or_else(|| io::Error::other("handle del WAL cerrado"))?;
        self.scratch.clear();
        record.encode_into(&mut self.scratch);
        let original_len = handle.metadata()?.len();
        if let Err(error) = handle.write_all(&self.scratch) {
            return Err(rollback_append(handle, original_len, error));
        }
        if sync {
            if let Err(error) = handle.sync_all() {
                return Err(rollback_append(handle, original_len, error));
            }
        }
        self.bytes_appended += self.scratch.len() as u64;
        Ok(())
    }

    /// Cierra el handle con fsync (imprescindible antes de renombrar en Windows).
    pub fn close(&mut self) -> io::Result<()> {
        match self.handle.take() {
            Some(handle) => handle.sync_all(),
            None => Ok(()),
        }
    }

    /// Reabre el handle en modo append (tras una compactación).
    pub fn reopen(&mut self) -> io::Result<()> {
        self.close()?;
        self.handle = Some(
            OpenOptions::new()
                .append(true)
                .create(true)
                .open(&self.path)?,
        );
        Ok(())
    }
}

/// Escribe un snapshot completo (solo entradas vivas, como SETs) y lo sincroniza.
pub fn write_snapshot(path: &Path, entries: &[Entry], timestamp_ms: u64) -> io::Result<u64> {
    let mut handle = File::create(path)?;
    let mut scratch = Vec::new();
    let mut bytes = 0u64;
    for (key, value) in entries {
        scratch.clear();
        Record::set(key.clone(), value.clone(), timestamp_ms).encode_into(&mut scratch);
        handle.write_all(&scratch)?;
        bytes += scratch.len() as u64;
    }
    handle.sync_all()?;
    Ok(bytes)
}

/// Deriva la ruta hermana `<wal><sufijo>` (p. ej. `kv-rs.wal.bak`).
pub fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

/// Trunca el archivo a `len` bytes (usado por el tail healing).
pub fn truncate_file(path: &Path, len: u64) -> io::Result<()> {
    let handle = OpenOptions::new().write(true).open(path)?;
    handle.set_len(len)?;
    handle.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_set() -> Record {
        Record::set(
            b"usuario:42".to_vec(),
            vec![1, 2, 3, 0xFF],
            1_700_000_000_000,
        )
    }

    #[test]
    fn roundtrip_set_y_delete() {
        let set = sample_set();
        let del = Record::delete(b"usuario:42".to_vec(), 1_700_000_000_001);
        assert_eq!(del.value.len(), 0);
        assert_eq!(del.encoded_len(), HEADER_LEN + del.key.len());

        let mut buf = Vec::new();
        set.encode_into(&mut buf);
        del.encode_into(&mut buf);
        let mut dec = Decoder::new(&buf);
        assert_eq!(dec.next_record().unwrap().unwrap(), set);
        assert_eq!(dec.next_record().unwrap().unwrap(), del);
        assert!(dec.next_record().unwrap().is_none());
        assert_eq!(dec.offset(), buf.len());
    }

    #[test]
    fn rechaza_cola_incompleta() {
        let bytes = sample_set().encode();
        for cut in [1, 7, HEADER_LEN, HEADER_LEN + 3] {
            let rec = recover(&bytes[..cut]);
            assert_eq!(rec.records.len(), 0, "cut={cut}");
            assert!(rec.error.is_some(), "cut={cut}");
            assert_eq!(rec.valid_len, 0, "cut={cut}");
            assert_eq!(rec.truncated_bytes, cut as u64, "cut={cut}");
        }
    }

    #[test]
    fn rechaza_crc_corrupto() {
        let mut bytes = sample_set().encode();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xFF;
        let rec = recover(&bytes);
        assert!(matches!(
            rec.error,
            Some(DecodeError::CrcMismatch { offset: 0, .. })
        ));
        assert_eq!(rec.records.len(), 0);
    }

    #[test]
    fn rechaza_magic_corrupto() {
        let mut bytes = sample_set().encode();
        bytes[2] = b'X';
        let rec = recover(&bytes);
        assert!(matches!(
            rec.error,
            Some(DecodeError::BadMagic { offset: 0 })
        ));
        assert_eq!(rec.records.len(), 0);
    }

    #[test]
    fn rechaza_longitudes_imposibles() {
        let mut bytes = vec![0u8; 64];
        bytes[..4].copy_from_slice(&MAGIC);
        let rec = recover(&bytes);
        assert!(matches!(
            rec.error,
            Some(DecodeError::BadLengths { offset: 0 })
        ));
    }

    #[test]
    fn recover_con_cola_basura() {
        let mut buf = Vec::new();
        Record::set(b"a".to_vec(), b"1".to_vec(), 1).encode_into(&mut buf);
        Record::delete(b"b".to_vec(), 2).encode_into(&mut buf);
        buf.extend_from_slice(b"XXXX basura");
        let rec = recover(&buf);
        assert_eq!(rec.records.len(), 2);
        assert_eq!(rec.truncated_bytes, 11);
        assert!(rec.error.is_some());
    }

    #[test]
    fn limpio_termina_en_eof() {
        let mut buf = Vec::new();
        Record::set(b"a".to_vec(), b"1".to_vec(), 1).encode_into(&mut buf);
        let rec = recover(&buf);
        assert_eq!(rec.records.len(), 1);
        assert_eq!(rec.valid_len, buf.len() as u64);
        assert_eq!(rec.truncated_bytes, 0);
        assert!(rec.error.is_none());
    }

    #[test]
    fn buffer_vacio_es_estado_valido() {
        let rec = recover(&[]);
        assert_eq!(rec.records.len(), 0);
        assert_eq!(rec.valid_len, 0);
        assert!(rec.error.is_none());
    }
}
