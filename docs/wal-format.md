# SPEC.md — kv.rs

Especificación normativa del motor clave-valor embebido. Cualquier cambio de
diseño empieza aquí y se refleja después en código y tests.

## 1. Objetivos y no-objetivos

**Objetivos**
- Almacén clave-valor embebido, thread-safe: estado vivo en
  `Arc<RwLock<HashMap<Vec<u8>, Vec<u8>>>>`, persistencia en disco vía WAL.
- Durabilidad por escritura: cada SET/DELETE se apendea al WAL y se sincroniza
  (`sync_all`) antes de confirmar.
- Integridad verificable: CRC-32 por registro; recuperación automática al abrir.
- Compactación manual que purga registros muertos (sobrescritos o borrados).
- Cero servicios externos: un binario Rust, una librería `cdylib`, un script Python.

**No-objetivos (v1)**
- Servidor de red, réplicas, acceso multi-proceso al mismo directorio.
- Transacciones multi-clave ni aislamiento serializable.
- Compresión, TTL, índices secundarios, iteradores ordenados en disco.

## 2. Arquitectura

```
┌──────────────┐   subprocess    ┌──────────────────────┐
│  CLI (clap)  │◄────────────────┤  bindings/kv_rs.py │
└──────┬───────┘                 └──────────┬───────────┘
       │ usa como librería                  │ ctypes (ABI C)
       ▼                                    ▼
┌─────────────────────────────────────────────────────────┐
│                     KvStore (engine)                     │
│  Arc<RwLock<HashMap<Vec<u8>, Vec<u8>>>>   ← estado vivo  │
│  Mutex<WalWriter>                          ← solo disco  │
└───────────────────────────┬─────────────────────────────-┘
                            ▼
        <dir>/kv-rs.wal   (+ .bak y .tmp solo durante compactación)
```

Módulos: `crc32` (checksum), `wal` (formato binario + E/S), `engine`
(orquestación y API pública), `ffi` (ABI C), `main` (CLI/REPL).

## 3. Modelo de datos

- **Clave**: bytes arbitrarios, **no vacía**, ≤ 1 MiB (`MAX_KEY_LEN`).
- **Valor**: bytes arbitrarios, ≤ 16 MiB (`MAX_VALUE_LEN`); el valor vacío es válido.
- Escrituras: *last-writer-wins* según el orden físico del WAL.
- Lecturas: O(1), nunca tocan disco.
- `delete` de una clave inexistente: no-op que devuelve `false` y **no** escribe
  registro en el WAL.
- Un solo proceso dueño del directorio de datos; no hay locking inter-proceso.

## 4. Formato binario del registro del WAL

Todo entero en **little-endian**. Registro = cabecera fija de 25 bytes + payload:

| Campo    | Offset  | Tamaño | Tipo    | Contenido                                   |
|----------|---------|--------|---------|---------------------------------------------|
| `magic`  | 0       | 4      | bytes   | `4B 49 50 31` ("KIP1")                      |
| `crc32`  | 4       | 4      | u32 LE  | CRC-32 IEEE de los bytes `[8 .. fin]`       |
| `op`     | 8       | 1      | u8      | `0x01` = SET, `0x02` = DELETE               |
| `ts_ms`  | 9       | 8      | u64 LE  | milisegundos Unix de la operación           |
| `klen`   | 17      | 4      | u32 LE  | longitud de la clave (> 0, ≤ 1 MiB)         |
| `vlen`   | 21      | 4      | u32 LE  | longitud del valor (0 en DELETE)            |
| `key`    | 25      | klen   | bytes   | clave                                       |
| `value`  | 25+klen | vlen   | bytes   | valor (vacío en DELETE)                     |

Notas:
- El CRC **no** cubre `magic` ni el propio campo CRC: el magic se valida por
  igualdad; el CRC cubre `op + ts_ms + klen + vlen + key + value`, de modo que
  una cabecera con longitudes absurdas se detecta aunque sus bytes sean coherentes.
- CRC-32 IEEE 802.3 (polinomio reflejado `0xEDB88320`, init `0xFFFFFFFF`,
  xor-out `0xFFFFFFFF`), compatible con zlib/gzip/PNG. Implementación propia
  en `src/crc32.rs` (sin dependencias).
- El formato es autocontenido: no existe cabecera de archivo global, por lo que
  cualquier prefijo de un WAL es un estado válido y recuperable.
- El decodificador rechaza además: `op` desconocido, DELETE con `vlen != 0`,
  `klen == 0` y longitudes por encima de los máximos.

## 5. Escritura (ruta SET/DELETE)

1. Validar clave/valor (no vacía, límites de tamaño).
2. Adquirir `Mutex<WalWriter>` y después `RwLock` en escritura (orden fijo).
3. Serializar el registro y `write_all`; si `sync_writes`, `sync_all`.
4. Solo si el append tuvo éxito: mutar el mapa (**WAL-first**: si el disco
   falla, la memoria no se muta y la operación devuelve error).
5. Liberar los candados en orden inverso.

Con `--no-sync` se omite el fsync por escritura (rápido, mayor ventana de
pérdida ante corte de energía).

## 6. Recuperación (`KvStore::open`)

1. **Resolución del estado de compactación** (ver §7.2).
2. Leer el archivo WAL completo a memoria.
3. Reproducción secuencial: para cada registro validar `magic` → longitudes
   sanas → CRC → `op`, y aplicar SET (insert) o DELETE (remove).
4. **Política stop-at-first-bad**: ante el primer registro inválido se detiene
   la reproducción; se conserva el prefijo válido y el archivo se **trunca** en
   ese offset (*tail healing*). Fundamento: saltar el daño podría resucitar
   claves cuyo DELETE quedó situado después del registro corrupto.
5. Las estadísticas de la apertura quedan expuestas en `stats()`:
   `replayed` (registros aplicados) y `truncated_bytes` (bytes descartados).

## 7. Compactación

### 7.1 Protocolo (sosteniendo el Mutex del WAL)

1. Snapshot del mapa (solo entradas vivas).
2. Escribir el snapshot como registros SET en `kv-rs.wal.tmp` + fsync.
3. Cerrar el handle del WAL (en Windows no se puede renombrar un archivo abierto).
4. `rename(kv-rs.wal → kv-rs.wal.bak)`.
5. `rename(kv-rs.wal.tmp → kv-rs.wal)`.
6. Borrar `kv-rs.wal.bak` (best-effort) y reabrir el writer en append.

Se purgan: SETs sobreescritos y registros DELETE. Los timestamps del snapshot
se regeneran (son metadata informativa, no semántica: el orden de replay es el
orden físico del archivo).

### 7.2 Matriz de recuperación tras caída durante compactación

| Estado encontrado al abrir       | Interpretación                          | Acción de `open`                  |
|----------------------------------|-----------------------------------------|-----------------------------------|
| `wal` presente, sin `bak`/`tmp`  | normal                                  | replay normal                     |
| `wal` + `bak` (+ `tmp` posible)  | crash tras el swap (pasos 5–6)          | borrar `bak`/`tmp`; usar `wal`    |
| sin `wal`, con `bak`             | crash entre los dos renames (paso 4)    | `bak → wal`; borrar `tmp`         |
| `wal` + `tmp`, sin `bak`         | crash antes del primer rename           | borrar `tmp`                      |
| sin `wal`, sin `bak`, sin `tmp`  | base de datos nueva                     | crear `wal`                       |

En todos los casos el resultado es consistente: el snapshot nuevo (`tmp`) es
funcionalmente equivalente al `bak` que lo precede.

## 8. Concurrencia

- Estado: `Arc<RwLock<HashMap<Vec<u8>, Vec<u8>>>>` (lectores concurrentes,
  escritor exclusivo).
- Disco: `Mutex<WalWriter>` (un append a la vez ⇒ el orden físico del WAL es
  el orden lógico de las operaciones).
- **Orden de adquisición siempre `wal` → `map`**; los lectores solo toman
  `map.read` ⇒ no existe posibilidad de deadlock.
- Un lock envenenado (pánico de otro hilo mientras lo sostenía) produce
  `KvError::LockPoisoned`: no se continúa sobre un estado posiblemente
  inconsistente.
- `compact()` sostiene el Mutex del WAL (bloquea escritores un rato) y toma un
  read-lock breve del mapa para el snapshot.

## 9. Interfaces

### 9.1 CLI (`kv-rs`)

Flags globales: `--path <dir>` (default `kv-rs-data`, env `KV_RS_PATH`),
`--no-sync`.

| Comando                  | Efecto                              | exit code |
|--------------------------|-------------------------------------|-----------|
| `set <k> <v>`            | crea o sobrescribe                  | 0 / 2 error |
| `get <k>`                | imprime el valor o `nil`            | 0 / 1 nil |
| `del <k>` (alias `delete`)| elimina                            | 0 / 1 nil |
| `compact`                | compacta e imprime reporte          | 0 / 2 error |
| `stats`                  | imprime líneas `clave=valor`        | 0 / 2 error |
| `scan`                   | lista claves vivas                  | 0 / 2 error |
| `shell` (modo default)   | REPL interactivo                    | 0 |

### 9.2 ABI C (cdylib, consumida por ctypes)

| Función | Contrato |
|---|---|
| `kv_rs_open(dir*) -> handle` | abre/crea el store; `NULL` en error |
| `kv_rs_set(h, k*, klen, v*, vlen) -> i32` | 0 ok; < 0 error |
| `kv_rs_get(h, k*, klen, out**, outlen*) -> i32` | 0 ok, 1 nil, < 0 error; buffer liberado con `kv_rs_free` |
| `kv_rs_del(h, k*, klen) -> i32` | 0 borrado, 1 nil, < 0 error |
| `kv_rs_compact(h, *keys, *before, *after) -> i32` | 0 ok |
| `kv_rs_count(h) -> usize` | número de claves vivas |
| `kv_rs_stats(h) -> char*` | texto `clave=valor`; liberar con `kv_rs_free_string` |
| `kv_rs_free(p*, len)` / `kv_rs_free_string(char*)` / `kv_rs_close(h)` | gestión de memoria |

Códigos de retorno: `0` ok, `1` no encontrado, `-1` argumento nulo, `-2`
error de E/S o lock, `-3` clave/valor inválido.

### 9.3 Binding Python (`bindings/kv_rs.py`)

- **Backend ctypes** (preferido): carga `target/{debug,release}/kv_rs_core.dll`
  (Windows), `libkv_rs_core.so` (Linux) o `libkv_rs_core.dylib` (macOS).
  La cdylib se llama `kv_rs_core` para no colisionar con el binario `kv-rs`.
  Soporta claves/valores binarios arbitrarios.
- **Backend cli**: invoca el binario con `subprocess` usando los formatos de
  §9.1. Orientado a texto (UTF-8).
- Selección: `KV_RS_LIB` fuerza la librería; `KV_RS_BIN` fuerza el binario;
  `KvStore(backend="ctypes"|"cli")` fuerza explícitamente; en modo `auto`
  prefiere librería y cae al binario. Si no hay nada compilado, error claro
  pidiendo `cargo build`.

## 10. Garantías y límites

- **Durabilidad**: con fsync por defecto, una operación confirmada sobrevive a
  crash de proceso y a corte de energía (salvo `--no-sync`).
- **Consistencia tras crash**: el estado recuperado es exactamente el que
  produce el prefijo de operaciones cuyo último byte llegó íntegro a disco.
- **Aislamiento del daño**: un bit corrupto invalida, como máximo, el sufijo
  del WAL desde ese registro; el prefijo anterior se conserva y el archivo se
  sana automáticamente.
- **No garantiza**: atomicidad multi-clave; recuperación del prefijo si el daño
  alcanza al primer registro (el estado queda vacío pero usable); concurrencia
  multi-proceso sobre el mismo directorio.

## 11. Rendimiento esperado

- `set`/`del`: dominados por `sync_all` (~0,1 ms en NVMe, ~5 ms en HDD).
  Usar `--no-sync` para cargas masivas.
- `get`: ~100 ns (hash en memoria, cero E/S).
- `compact`: O(estado vivo) + renames atómicos.
