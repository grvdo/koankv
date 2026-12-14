//! ABI C mínima para bindings (ctypes sobre la `cdylib`). Ver `SPEC.md` §9.2.
//!
//! Contrato:
//! * Todas las funciones son `unsafe` en Rust: el caller garantiza punteros
//!   válidos y un handle obtenido de `kv_rs_open` (no liberado aún).
//! * El store se abre con `kv_rs_open` y se libera con `kv_rs_close`.
//! * Retornos: `0` ok, `1` no encontrado, negativo = error.
//! * Los buffers devueltos se liberan con `kv_rs_free(ptr, len)`; las
//!   cadenas con `kv_rs_free_string`.
//!
//! Es el único módulo con `unsafe` del proyecto (convención en.

use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int};
use std::path::Path;

use crate::engine::{KvError, KvStore};

const OK: c_int = 0;
/// La clave no existe (get/del).
const NOT_FOUND: c_int = 1;
const ERR_NULL: c_int = -1;
const ERR_IO: c_int = -2;
const ERR_KEY: c_int = -3;

/// Referencia validada al store (no nula).
fn as_store<'a>(db: *mut KvStore) -> Option<&'a KvStore> {
    if db.is_null() {
        None
    } else {
        // SAFETY: el caller solo puede obtener este puntero de `kv_rs_open`
        // y debe liberarlo con `kv_rs_close` (no hay uso-after-free gestionado).
        Some(unsafe { &*db })
    }
}

/// Slice validado a partir de un puntero crudo + longitud.
fn slice_from<'a>(ptr: *const u8, len: usize) -> Option<&'a [u8]> {
    if ptr.is_null() {
        return if len == 0 { Some(&[]) } else { None };
    }
    // SAFETY: el caller garantiza que `ptr` apunta a `len` bytes legibles.
    Some(unsafe { std::slice::from_raw_parts(ptr, len) })
}

/// Convierte un `Vec<u8>` en (puntero, longitud) propiedad del caller.
fn vec_into_raw(value: Vec<u8>) -> (*mut u8, usize) {
    let value = value.into_boxed_slice();
    let len = value.len();
    (Box::into_raw(value) as *mut u8, len)
}

/// Mapea `KvError` a código de retorno C.
fn err_code(e: &KvError) -> c_int {
    match e {
        KvError::KeyEmpty | KvError::KeyTooLarge { .. } | KvError::ValueTooLarge { .. } => ERR_KEY,
        KvError::Io(_) | KvError::LockPoisoned(_) => ERR_IO,
    }
}

/// Abre (o crea) un store en el directorio `dir` (cadena C UTF-8).
/// Devuelve un handle opaco o `NULL` en error. Liberar con `kv_rs_close`.
///
/// # Safety
/// `dir` debe apuntar a una cadena C UTF-8 terminada en NUL y válida durante
/// la llamada.
#[no_mangle]
pub unsafe extern "C" fn kv_rs_open(dir: *const c_char) -> *mut KvStore {
    if dir.is_null() {
        return std::ptr::null_mut();
    }
    let dir = unsafe { CStr::from_ptr(dir) };
    let dir = match dir.to_str() {
        Ok(s) => s,
        Err(_) => return std::ptr::null_mut(),
    };
    match KvStore::open(Path::new(dir)) {
        Ok(store) => Box::into_raw(Box::new(store)),
        Err(_) => std::ptr::null_mut(),
    }
}

/// Inserta o sobrescribe `key = value`. Retorna `0` ok, negativo en error.
///
/// # Safety
/// `db` debe ser un handle válido de `kv_rs_open` aún no liberado; `key` y
/// `value` deben apuntar a `key_len`/`value_len` bytes legibles.
#[no_mangle]
pub unsafe extern "C" fn kv_rs_set(
    db: *mut KvStore,
    key: *const u8,
    key_len: usize,
    value: *const u8,
    value_len: usize,
) -> c_int {
    let store = match as_store(db) {
        Some(s) => s,
        None => return ERR_NULL,
    };
    let (k, v) = match (slice_from(key, key_len), slice_from(value, value_len)) {
        (Some(k), Some(v)) => (k, v),
        _ => return ERR_NULL,
    };
    match store.set(k, v) {
        Ok(()) => OK,
        Err(e) => err_code(&e),
    }
}

/// Lee `key`. Escribe el buffer resultante en `out_value`/`out_len`
/// (propiedad del caller: liberar con `kv_rs_free`).
/// Retorna `0` encontrado, `1` no encontrado, negativo en error.
///
/// # Safety
/// `db` debe ser un handle válido; `key` apunta a `key_len` bytes legibles;
/// `out_value` y `out_len` deben ser punteros válidos para escritura.
#[no_mangle]
pub unsafe extern "C" fn kv_rs_get(
    db: *mut KvStore,
    key: *const u8,
    key_len: usize,
    out_value: *mut *mut u8,
    out_len: *mut usize,
) -> c_int {
    let store = match as_store(db) {
        Some(s) => s,
        None => return ERR_NULL,
    };
    if out_value.is_null() || out_len.is_null() {
        return ERR_NULL;
    }
    let k = match slice_from(key, key_len) {
        Some(k) => k,
        None => return ERR_NULL,
    };
    // Estado por defecto antes de cualquier retorno.
    unsafe {
        *out_value = std::ptr::null_mut();
        *out_len = 0;
    }
    match store.get(k) {
        Ok(Some(value)) => {
            let (ptr, len) = vec_into_raw(value);
            unsafe {
                *out_value = ptr;
                *out_len = len;
            }
            OK
        }
        Ok(None) => NOT_FOUND,
        Err(e) => err_code(&e),
    }
}

/// Elimina `key`. Retorna `0` borrado, `1` no existía, negativo en error.
///
/// # Safety
/// `db` debe ser un handle válido; `key` apunta a `key_len` bytes legibles.
#[no_mangle]
pub unsafe extern "C" fn kv_rs_del(db: *mut KvStore, key: *const u8, key_len: usize) -> c_int {
    let store = match as_store(db) {
        Some(s) => s,
        None => return ERR_NULL,
    };
    let k = match slice_from(key, key_len) {
        Some(k) => k,
        None => return ERR_NULL,
    };
    match store.delete(k) {
        Ok(true) => OK,
        Ok(false) => NOT_FOUND,
        Err(e) => err_code(&e),
    }
}

/// Compacta el WAL. Si los punteros de salida no son nulos, escribe el número
/// de claves vivas y los bytes antes/después. Retorna `0` ok, negativo en error.
///
/// # Safety
/// `db` debe ser un handle válido; los punteros de salida deben ser nulos o
/// apuntar a memoria escribible de tipo `u64`.
#[no_mangle]
pub unsafe extern "C" fn kv_rs_compact(
    db: *mut KvStore,
    out_keys: *mut u64,
    out_before: *mut u64,
    out_after: *mut u64,
) -> c_int {
    let store = match as_store(db) {
        Some(s) => s,
        None => return ERR_NULL,
    };
    match store.compact() {
        Ok(report) => {
            unsafe {
                if !out_keys.is_null() {
                    *out_keys = report.keys as u64;
                }
                if !out_before.is_null() {
                    *out_before = report.bytes_before;
                }
                if !out_after.is_null() {
                    *out_after = report.bytes_after;
                }
            }
            OK
        }
        Err(e) => err_code(&e),
    }
}

/// Número de claves vivas (0 si el handle es nulo o el lock está envenenado).
///
/// # Safety
/// `db` debe ser nulo o un handle válido aún no liberado.
#[no_mangle]
pub unsafe extern "C" fn kv_rs_count(db: *mut KvStore) -> usize {
    match as_store(db) {
        Some(store) => store.len().unwrap_or(0),
        None => 0,
    }
}

/// Estadísticas como texto `clave=valor` (mismo formato que el CLI).
/// Retorna cadena C propiedad del caller (liberar con `kv_rs_free_string`)
/// o `NULL` en error.
///
/// # Safety
/// `db` debe ser un handle válido aún no liberado.
#[no_mangle]
pub unsafe extern "C" fn kv_rs_stats(db: *mut KvStore) -> *mut c_char {
    let store = match as_store(db) {
        Some(s) => s,
        None => return std::ptr::null_mut(),
    };
    match store.stats_text() {
        Ok(text) => match CString::new(text) {
            Ok(c) => c.into_raw(),
            Err(_) => std::ptr::null_mut(),
        },
        Err(_) => std::ptr::null_mut(),
    }
}

/// Libera un buffer devuelto por `kv_rs_get`.
///
/// # Safety
/// `ptr` debe provenir exactamente de `kv_rs_get` con su `len` original, y no
/// haber sido liberado antes.
#[no_mangle]
pub unsafe extern "C" fn kv_rs_free(ptr: *mut u8, len: usize) {
    if !ptr.is_null() {
        // SAFETY: el puntero y la longitud provienen de `vec_into_raw`.
        let slice = std::ptr::slice_from_raw_parts_mut(ptr, len);
        unsafe { drop(Box::from_raw(slice)); }
    }
}

/// Libera una cadena devuelta por `kv_rs_stats`.
///
/// # Safety
/// `s` debe provenir exactamente de `kv_rs_stats` y no haber sido liberada.
#[no_mangle]
pub unsafe extern "C" fn kv_rs_free_string(s: *mut c_char) {
    if !s.is_null() {
        // SAFETY: puntero proviene exactamente de `CString::into_raw`.
        unsafe {
            drop(CString::from_raw(s));
        }
    }
}

/// Cierra el store y libera su memoria. El handle queda inválido.
///
/// # Safety
/// `db` debe provenir exactamente de `kv_rs_open`, no haber sido liberado y
/// no volver a usarse tras la llamada.
#[no_mangle]
pub unsafe extern "C" fn kv_rs_close(db: *mut KvStore) {
    if !db.is_null() {
        // SAFETY: puntero proviene exactamente de `Box::into_raw` en `kv_rs_open`.
        unsafe {
            drop(Box::from_raw(db));
        }
    }
}
