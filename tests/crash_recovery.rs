//! Tests de caídas abruptas y corrupción: se manipula el archivo WAL entre
//! `drop(store)` y la siguiente `KvStore::open` (tal como dicta.

mod common;

use std::fs::{self, OpenOptions};
use std::io::Write;

use common::{file_len, tmp_dir, wal_file};
use kv_rs_core::wal::{self, Decoder};
use kv_rs_core::KvStore;

/// Escribe las claves k0..k(n-1) con valores v0..v(n-1).
fn poblar(store: &KvStore, n: u8) {
    for i in 0..n {
        store
            .set(format!("k{i}").as_bytes(), format!("v{i}").as_bytes())
            .unwrap();
    }
}

#[test]
fn cola_torneada_se_recupera_y_sana() {
    let dir = tmp_dir("torn-tail");
    let wal = wal_file(&dir);
    {
        let store = KvStore::open(&dir).unwrap();
        poblar(&store, 5);
    }
    // Simula un crash a mitad de la escritura del sexto registro (k5):
    // solo la mitad del registro llegó a disco.
    let record = wal::Record::set(b"k5".to_vec(), b"v5".to_vec(), 1_000).encode();
    let mut f = OpenOptions::new().append(true).open(&wal).unwrap();
    f.write_all(&record[..record.len() / 2]).unwrap();
    drop(f);

    let store = KvStore::open(&dir).unwrap();
    assert_eq!(
        store.len().unwrap(),
        5,
        "el registro torneado no debe aplicarse"
    );
    assert_eq!(store.get(b"k4").unwrap().as_deref(), Some(&b"v4"[..]));
    assert!(store.get(b"k5").unwrap().is_none());
    // La cola torneada (mitad de 29 bytes) quedó saneada en esta apertura.
    assert_eq!(
        store.stats().unwrap().truncated_bytes,
        record.len() as u64 / 2
    );

    // Tras sanar la cola, las escrituras funcionan y sobreviven a otro reinicio.
    store.set(b"k5", b"v5").unwrap();
    drop(store);
    let store = KvStore::open(&dir).unwrap();
    assert_eq!(store.len().unwrap(), 6);
    assert_eq!(store.get(b"k5").unwrap().as_deref(), Some(&b"v5"[..]));
}

#[test]
fn corrupcion_en_medio_trunca_desde_el_punto_danado() {
    let dir = tmp_dir("mid-corrupt");
    let wal = wal_file(&dir);
    {
        let store = KvStore::open(&dir).unwrap();
        poblar(&store, 5);
    }
    let bytes = fs::read(&wal).unwrap();

    // Localiza el offset del tercer registro (k2) con el decodificador público.
    let mut dec = Decoder::new(&bytes);
    let mut target = 0usize;
    for _ in 0..3 {
        target = dec.offset();
        dec.next_record().unwrap().unwrap();
    }

    // Corrompe el primer byte de la clave de k2 → CRC inválido.
    let mut corrupto = bytes.clone();
    corrupto[target + wal::HEADER_LEN] ^= 0xFF;
    fs::write(&wal, corrupto).unwrap();

    // Política stop-at-first-bad (SPEC §6): solo sobreviven k0 y k1.
    let store = KvStore::open(&dir).unwrap();
    assert!(store.get(b"k0").unwrap().is_some());
    assert!(store.get(b"k1").unwrap().is_some());
    assert!(store.get(b"k2").unwrap().is_none());
    assert!(store.get(b"k3").unwrap().is_none());
    assert_eq!(store.len().unwrap(), 2);

    // El archivo quedó saneado: una escritura nueva sobrevive al reinicio.
    store.set(b"post", b"ok").unwrap();
    drop(store);
    let store = KvStore::open(&dir).unwrap();
    assert_eq!(store.len().unwrap(), 3);
    assert_eq!(store.get(b"post").unwrap().as_deref(), Some(&b"ok"[..]));
}

#[test]
fn bytes_en_cero_al_final_se_descartan() {
    // Patrón real de crash: región de ceros escrita por el sistema de archivos.
    let dir = tmp_dir("zero-tail");
    let wal = wal_file(&dir);
    {
        let store = KvStore::open(&dir).unwrap();
        poblar(&store, 3);
    }
    let mut f = OpenOptions::new().append(true).open(&wal).unwrap();
    f.write_all(&[0u8; 64]).unwrap();
    drop(f);

    let store = KvStore::open(&dir).unwrap();
    assert_eq!(store.len().unwrap(), 3);
    // 3 registros de 25 + 2 + 2 = 29 bytes: la cola de ceros se sanó.
    assert_eq!(file_len(&wal), 3 * 29);
    assert_eq!(store.stats().unwrap().truncated_bytes, 64);
}

#[test]
fn magic_corrupto_en_primer_registro_deja_estado_vacio_usable() {
    let dir = tmp_dir("bad-magic");
    let wal = wal_file(&dir);
    {
        let store = KvStore::open(&dir).unwrap();
        poblar(&store, 3);
    }
    let mut bytes = fs::read(&wal).unwrap();
    let original_len = bytes.len() as u64;
    bytes[0] ^= 0xFF; // primer magic byte
    fs::write(&wal, bytes).unwrap();

    let store = KvStore::open(&dir).unwrap();
    assert_eq!(store.len().unwrap(), 0);
    let stats = store.stats().unwrap();
    assert_eq!(
        stats.truncated_bytes, original_len,
        "todo el archivo se descartó"
    );
    assert_eq!(stats.wal_bytes, 0, "el archivo quedó sanado a cero bytes");

    // El store queda perfectamente usable.
    store.set(b"nueva", b"entrada").unwrap();
    drop(store);
    let store = KvStore::open(&dir).unwrap();
    assert_eq!(store.len().unwrap(), 1);
    assert_eq!(
        store.get(b"nueva").unwrap().as_deref(),
        Some(&b"entrada"[..])
    );
}

#[test]
fn op_desconocida_en_medio_se_detecta_por_crc() {
    // Un byte volteado en el campo op produce CRC inválido (el op real no se
    // alcanza a usar): el daño se aísla en el sufijo desde ese registro.
    let dir = tmp_dir("bad-op");
    let wal = wal_file(&dir);
    {
        let store = KvStore::open(&dir).unwrap();
        poblar(&store, 4);
    }
    let bytes = fs::read(&wal).unwrap();
    // Offset del segundo registro:
    let mut dec = Decoder::new(&bytes);
    let mut target = 0usize;
    for _ in 0..2 {
        target = dec.offset();
        dec.next_record().unwrap().unwrap();
    }
    let mut corrupto = bytes.clone();
    corrupto[target + 8] = 0x7F; // op inválido (el CRC no coincidirá)
    fs::write(&wal, corrupto).unwrap();

    let store = KvStore::open(&dir).unwrap();
    assert_eq!(store.len().unwrap(), 1);
    assert!(store.get(b"k0").unwrap().is_some());
    assert!(store.get(b"k1").unwrap().is_none());
}

#[test]
fn crash_tras_primer_rename_recupera_desde_bak() {
    let dir = tmp_dir("crash-compact-bak");
    let wal = wal_file(&dir);
    {
        let store = KvStore::open(&dir).unwrap();
        poblar(&store, 4);
    }
    // Simula caída justo después del paso 4 de la compactación (SPEC §7.1):
    // wal renombrado a .bak, tmp aún no promocionado.
    fs::rename(&wal, dir.join("kv-rs.wal.bak")).unwrap();
    assert!(!wal.exists());

    let store = KvStore::open(&dir).unwrap();
    assert_eq!(store.len().unwrap(), 4, "el .bak debe promocionarse a wal");
    assert!(wal.exists());
    assert!(!dir.join("kv-rs.wal.bak").exists());

    // Y sigue siendo persistente.
    store.set(b"extra", b"1").unwrap();
    drop(store);
    let store = KvStore::open(&dir).unwrap();
    assert_eq!(store.len().unwrap(), 5);
}

#[test]
fn tmp_huerfano_y_bak_obsoleto_se_limpian() {
    let dir = tmp_dir("stale-files");
    {
        let store = KvStore::open(&dir).unwrap();
        poblar(&store, 2);
    }
    // Estado imposible de produzca una compactación sana, pero posible tras
    // un crash: tmp parcial y bak obsoleto. open() debe descartarlos.
    fs::write(
        dir.join("kv-rs.wal.tmp"),
        b"snapshot hu\x00e9rfano parcial",
    )
    .unwrap();
    fs::write(dir.join("kv-rs.wal.bak"), b"bak obsoleto").unwrap();

    let store = KvStore::open(&dir).unwrap();
    assert_eq!(store.len().unwrap(), 2, "el estado vive en kv-rs.wal");
    assert!(!dir.join("kv-rs.wal.tmp").exists());
    assert!(!dir.join("kv-rs.wal.bak").exists());
}

#[test]
fn compactacion_sobre_wal_corrupto_no_revive_borrados() {
    // Escenario: SET k=old, DELETE k y un tercer registro válido que luego se
    // corrompe. El prefijo válido incluye el DELETE: k no debe resucitar.
    let dir = tmp_dir("no-resurrect");
    let wal = wal_file(&dir);
    {
        let store = KvStore::open(&dir).unwrap();
        store.set(b"k", b"old").unwrap();
        assert!(store.delete(b"k").unwrap());
        store.set(b"otro", b"1").unwrap();
    }
    let bytes = fs::read(&wal).unwrap();
    let mut corrupto = bytes.clone();
    let last = corrupto.len() - 1;
    corrupto[last] ^= 0xFF; // daña el tercer registro (SET otro)
    fs::write(&wal, corrupto).unwrap();

    let store = KvStore::open(&dir).unwrap();
    assert_eq!(
        store.get(b"k").unwrap(),
        None,
        "el DELETE del prefijo válido manda"
    );
    assert_eq!(
        store.get(b"otro").unwrap(),
        None,
        "el registro dañado se descarta"
    );
    assert!(
        file_len(&wal) < bytes.len() as u64,
        "la cola corrupta se sanó"
    );

    // Reapertura estable y usable.
    store.set(b"nueva", b"escritura").unwrap();
    drop(store);
    let store = KvStore::open(&dir).unwrap();
    assert_eq!(store.get(b"k").unwrap(), None);
    assert_eq!(
        store.get(b"nueva").unwrap().as_deref(),
        Some(&b"escritura"[..])
    );
}

#[test]
fn ciclo_repetido_de_reinicios_es_estable() {
    let dir = tmp_dir("restart-loop");
    let mut expected: std::collections::HashMap<Vec<u8>, Vec<u8>> =
        std::collections::HashMap::new();
    for round in 0..5u32 {
        let store = KvStore::open(&dir).unwrap();
        assert_eq!(store.len().unwrap(), expected.len(), "round {round}");
        for (k, v) in &expected {
            assert_eq!(
                store.get(k).unwrap().as_deref(),
                Some(v.as_slice()),
                "round {round}"
            );
        }
        let key = format!("r{round}");
        let value = format!("valor-{round}");
        store.set(key.as_bytes(), value.as_bytes()).unwrap();
        expected.insert(key.into_bytes(), value.into_bytes());
        drop(store);
    }
    let store = KvStore::open(&dir).unwrap();
    assert_eq!(store.len().unwrap(), 5);
}
