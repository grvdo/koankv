//! Tests de integración: ciclo de vida, persistencia, compactación,
//! claves/valores binarios y límites del formato.

mod common;

use std::fs;

use common::{file_len, tmp_dir, wal_file};
use kv_rs_core::wal;
use kv_rs_core::{KvError, KvStore};

#[test]
fn ciclo_set_get_del_y_reapertura() {
    let dir = tmp_dir("basic");
    {
        let store = KvStore::open(&dir).unwrap();
        assert_eq!(store.len().unwrap(), 0);
        store.set(b"alpha", b"uno").unwrap();
        store.set(b"beta", b"dos").unwrap();
        assert_eq!(store.get(b"alpha").unwrap().as_deref(), Some(&b"uno"[..]));

        // Sobrescritura: last-writer-wins.
        store.set(b"alpha", b"uno-v2").unwrap();
        assert_eq!(
            store.get(b"alpha").unwrap().as_deref(),
            Some(&b"uno-v2"[..])
        );

        // Delete y delete repetido (no-op).
        assert!(store.delete(b"beta").unwrap());
        assert!(!store.delete(b"beta").unwrap());
        assert_eq!(store.get(b"beta").unwrap(), None);
    }

    // Reapertura = reinicio simulado: solo sobrevive alpha con su último valor.
    let store = KvStore::open(&dir).unwrap();
    assert_eq!(store.len().unwrap(), 1);
    assert_eq!(
        store.get(b"alpha").unwrap().as_deref(),
        Some(&b"uno-v2"[..])
    );
    assert_eq!(store.get(b"beta").unwrap(), None);
}

#[test]
fn persistencia_de_50_claves_tras_dos_reinicios() {
    let dir = tmp_dir("persist");
    {
        let store = KvStore::open(&dir).unwrap();
        for i in 0..50u32 {
            store
                .set(
                    format!("clave:{i:03}").as_bytes(),
                    format!("valor:{i}").as_bytes(),
                )
                .unwrap();
        }
    }
    {
        let store = KvStore::open(&dir).unwrap();
        assert_eq!(store.len().unwrap(), 50);
        for i in 0..50u32 {
            let expected = format!("valor:{i}");
            assert_eq!(
                store
                    .get(format!("clave:{i:03}").as_bytes())
                    .unwrap()
                    .as_deref(),
                Some(expected.as_bytes())
            );
        }
        for i in 0..10u32 {
            assert!(store.delete(format!("clave:{i:03}").as_bytes()).unwrap());
        }
    }
    let store = KvStore::open(&dir).unwrap();
    assert_eq!(store.len().unwrap(), 40);
    assert!(store.get(b"clave:000").unwrap().is_none());
    assert!(store.get(b"clave:049").unwrap().is_some());
}

#[test]
fn compactacion_reduce_el_wal_y_conserva_el_estado() {
    let dir = tmp_dir("compact");
    let wal = wal_file(&dir);
    let store = KvStore::open(&dir).unwrap();

    for i in 0..200u32 {
        store
            .set(format!("k{i:03}").as_bytes(), format!("v{i}").as_bytes())
            .unwrap();
    }
    for i in 0..100u32 {
        store
            .set(format!("k{i:03}").as_bytes(), b" overwritten".as_slice())
            .unwrap();
    }
    for i in 100..150u32 {
        assert!(store.delete(format!("k{i:03}").as_bytes()).unwrap());
    }

    let bytes_before = file_len(&wal);
    let report = store.compact().unwrap();
    let bytes_after = file_len(&wal);

    assert_eq!(report.keys, 150); // 200 - 50 borradas
    assert_eq!(report.bytes_before, bytes_before);
    assert_eq!(report.bytes_after, bytes_after);
    assert!(
        bytes_after < bytes_before,
        "la compactación debe purgar registros muertos"
    );

    // Estado intacto inmediatamente después de compactar.
    assert_eq!(store.len().unwrap(), 150);
    assert_eq!(
        store.get(b"k000").unwrap().as_deref(),
        Some(&b" overwritten"[..])
    );
    assert_eq!(
        store.get(b"k099").unwrap().as_deref(),
        Some(&b" overwritten"[..])
    );
    assert_eq!(store.get(b"k100").unwrap(), None);
    assert_eq!(store.get(b"k150").unwrap().as_deref(), Some(&b"v150"[..]));

    // Sobrevive a un reinicio.
    drop(store);
    let store = KvStore::open(&dir).unwrap();
    assert_eq!(store.len().unwrap(), 150);
    assert_eq!(
        store.get(b"k000").unwrap().as_deref(),
        Some(&b" overwritten"[..])
    );

    // Compactar de nuevo es estable en tamaño (ya no hay registros muertos).
    let second = store.compact().unwrap();
    assert_eq!(second.bytes_after, second.bytes_before);
}

#[test]
fn claves_y_valores_binarios() {
    let dir = tmp_dir("binary");
    let store = KvStore::open(&dir).unwrap();

    // Clave con NUL y 0xFF; valor con todos los valores de byte posibles.
    let key = vec![0u8, 1, 2, 0xFF, b'x'];
    let value: Vec<u8> = (0..=255u8).collect();
    store.set(&key, &value).unwrap();
    assert_eq!(store.get(&key).unwrap().as_deref(), Some(&value[..]));

    // Valor vacío permitido.
    store.set(b"vacio", b"").unwrap();
    assert_eq!(store.get(b"vacio").unwrap().as_deref(), Some(&b""[..]));

    // Valor grande (1 MiB).
    let big = vec![7u8; 1 << 20];
    store.set(b"big", &big).unwrap();
    assert_eq!(store.get(b"big").unwrap().as_deref(), Some(&big[..]));

    drop(store);
    let store = KvStore::open(&dir).unwrap();
    assert_eq!(store.get(&key).unwrap().as_deref(), Some(&value[..]));
    assert_eq!(store.get(b"big").unwrap().map(|v| v.len()), Some(1 << 20));
    assert_eq!(store.get(b"vacio").unwrap().as_deref(), Some(&b""[..]));
}

#[test]
fn entradas_invalidas_se_rechazan() {
    let dir = tmp_dir("limits");
    let store = KvStore::open(&dir).unwrap();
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
    // Nada de lo anterior debió mutar el estado.
    assert_eq!(store.len().unwrap(), 0);
}

#[test]
fn estadisticas_reflejan_operaciones_y_replay() {
    let dir = tmp_dir("stats");
    {
        let store = KvStore::open(&dir).unwrap();
        store.set(b"a", b"1").unwrap();
        store.set(b"b", b"2").unwrap();
        store.set(b"a", b"3").unwrap();
        store.delete(b"b").unwrap();
        let s = store.stats().unwrap();
        assert_eq!(s.keys, 1);
        assert_eq!(s.sets_appended, 3);
        assert_eq!(s.deletes_appended, 1);
        assert_eq!(s.records_replayed, 0);
        assert!(s.sync_writes);
    }
    let store = KvStore::open(&dir).unwrap();
    let s = store.stats().unwrap();
    assert_eq!(s.records_replayed, 4);
    assert_eq!(s.keys, 1);
    assert_eq!(s.truncated_bytes, 0);
    assert!(s.wal_bytes > 0);
}

#[test]
fn directorio_datos_ausente_se_crea() {
    let dir = tmp_dir("fresh").join("nivel1").join("nivel2");
    let store = KvStore::open(&dir).unwrap();
    store.set(b"x", b"y").unwrap();
    assert!(dir.join("kv-rs.wal").exists());
    drop(store);
    let store = KvStore::open(&dir).unwrap();
    assert_eq!(store.get(b"x").unwrap().as_deref(), Some(&b"y"[..]));
}

#[test]
fn archivo_wal_inexistente_con_archivo_ajeno_se_ignora() {
    // Un archivo que no es el WAL no debe afectar la recuperación.
    let dir = tmp_dir("foreign");
    fs::write(dir.join("otro-archivo.txt"), b"no soy un wal").unwrap();
    let store = KvStore::open(&dir).unwrap();
    assert_eq!(store.len().unwrap(), 0);
    store.set(b"k", b"v").unwrap();
}
