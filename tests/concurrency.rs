//! Tests de concurrencia: escritores/lectores en paralelo, clave compartida
//! (last-writer-wins) y compactación concurrente con escrituras.

mod common;

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use common::tmp_dir;
use kv_rs_core::KvStore;

#[test]
fn escritores_disjuntos_con_lectores_concurrentes() {
    let dir = tmp_dir("conc-disjoint");
    let store = Arc::new(KvStore::open(&dir).unwrap());
    const THREADS: usize = 6;
    const KEYS_PER_THREAD: usize = 120;

    let mut handles = Vec::new();
    for t in 0..THREADS {
        let st = Arc::clone(&store);
        handles.push(std::thread::spawn(move || {
            for i in 0..KEYS_PER_THREAD {
                st.set(
                    format!("t{t}:k{i}").as_bytes(),
                    format!("v{t}:{i}").as_bytes(),
                )
                .unwrap();
                // Lecturas concurrentes de claves propias y ajenas: nunca
                // error ni valores corruptos (vacío o válido).
                if i % 5 == 0 {
                    let _ = st
                        .get(format!("t{}:k{}", (t + 1) % THREADS, i).as_bytes())
                        .unwrap();
                    let _ = st.get(b"clave:que:nunca:existe").unwrap();
                }
            }
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }

    // Verificación en el mismo proceso.
    for t in 0..THREADS {
        for i in 0..KEYS_PER_THREAD {
            let expected = format!("v{t}:{i}");
            assert_eq!(
                store
                    .get(format!("t{t}:k{i}").as_bytes())
                    .unwrap()
                    .as_deref(),
                Some(expected.as_bytes())
            );
        }
    }

    // Y tras un reinicio (el WAL capturó todas las operaciones).
    drop(store);
    let store = KvStore::open(&dir).unwrap();
    assert_eq!(store.len().unwrap(), THREADS * KEYS_PER_THREAD);
    assert_eq!(store.get(b"t3:k7").unwrap().as_deref(), Some(&b"v3:7"[..]));
}

#[test]
fn clave_compartida_ultimo_escritor_gana() {
    let dir = tmp_dir("conc-shared");
    let store = Arc::new(KvStore::open(&dir).unwrap());
    const THREADS: usize = 8;
    const WRITES: usize = 60;

    let posibles: HashSet<Vec<u8>> = (0..THREADS)
        .flat_map(|t| (0..WRITES).map(move |i| format!("v{t}:{i}").into_bytes()))
        .collect();

    let mut handles = Vec::new();
    for t in 0..THREADS {
        let st = Arc::clone(&store);
        handles.push(std::thread::spawn(move || {
            for i in 0..WRITES {
                st.set(b"shared", format!("v{t}:{i}").as_bytes()).unwrap();
            }
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }

    // El valor final es el último write de ALGÚN hilo: un valor válido.
    let final_value = store.get(b"shared").unwrap().unwrap();
    assert!(
        posibles.contains(&final_value),
        "valor final inválido: {final_value:?}"
    );

    drop(store);
    let store = KvStore::open(&dir).unwrap();
    assert_eq!(store.get(b"shared").unwrap().unwrap(), final_value);
}

#[test]
fn compactacion_concurrente_con_escrituras() {
    let dir = tmp_dir("conc-compact");
    let store = Arc::new(KvStore::open(&dir).unwrap());
    const THREADS: usize = 4;
    const KEYS_PER_THREAD: usize = 80;

    let mut handles = Vec::new();
    for t in 0..THREADS {
        let st = Arc::clone(&store);
        handles.push(std::thread::spawn(move || {
            for i in 0..KEYS_PER_THREAD {
                let key = format!("t{t}:k{i}");
                // Dos escrituras por clave: deja registros muertos para que la
                // compactación tenga trabajo real durante las escrituras.
                st.set(key.as_bytes(), format!("v{t}:{i}-a").as_bytes())
                    .unwrap();
                st.set(key.as_bytes(), format!("v{t}:{i}-b").as_bytes())
                    .unwrap();
            }
        }));
    }
    let compactor_store = Arc::clone(&store);
    let compactor = std::thread::spawn(move || {
        for _ in 0..10 {
            compactor_store.compact().unwrap();
            std::thread::sleep(Duration::from_millis(5));
        }
    });

    for handle in handles {
        handle.join().unwrap();
    }
    compactor.join().unwrap();

    // Consistencia final: siempre el último valor de cada hilo.
    for t in 0..THREADS {
        for i in 0..KEYS_PER_THREAD {
            let expected = format!("v{t}:{i}-b");
            assert_eq!(
                store
                    .get(format!("t{t}:k{i}").as_bytes())
                    .unwrap()
                    .as_deref(),
                Some(expected.as_bytes())
            );
        }
    }

    drop(store);
    let store = KvStore::open(&dir).unwrap();
    assert_eq!(store.len().unwrap(), THREADS * KEYS_PER_THREAD);
}

#[test]
fn lectores_intensivos_durante_escrituras() {
    let dir = tmp_dir("conc-readers");
    let store = Arc::new(KvStore::open(&dir).unwrap());
    store.set(b"contador", b"inicial").unwrap();

    let writer_store = Arc::clone(&store);
    let writer = std::thread::spawn(move || {
        for i in 0..100u32 {
            writer_store
                .set(b"contador", format!("{i}").as_bytes())
                .unwrap();
        }
    });
    let readers: Vec<_> = (0..4)
        .map(|_| {
            let st = Arc::clone(&store);
            std::thread::spawn(move || {
                for _ in 0..200 {
                    let value = st.get(b"contador").unwrap();
                    // Valor válido: "inicial" o un número textual; jamás basura.
                    if let Some(v) = value {
                        assert!(v == b"inicial" || v.iter().all(|b| b.is_ascii_digit()));
                    }
                }
            })
        })
        .collect();
    writer.join().unwrap();
    for reader in readers {
        reader.join().unwrap();
    }
    assert_eq!(store.get(b"contador").unwrap().as_deref(), Some(&b"99"[..]));
}
