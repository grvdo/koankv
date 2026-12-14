# kv.rs

kv.rs es un almacén clave-valor embebido, escrito en Rust, para guardar pares simples sin montar un servidor. Lo hice para tener persistencia local con una interfaz pequeña: una CLI para probarlo y un binding Python para usarlo desde scripts.

## Cómo funciona

El estado activo vive en un `HashMap` en memoria. Cada escritura se agrega primero a un WAL binario, con longitudes explícitas y CRC-32; al abrir, kv.rs reproduce los registros válidos y recorta una cola incompleta o dañada. `compact` escribe un snapshot temporal y lo intercambia con el WAL para retirar operaciones ya obsoletas.

El CLI y la biblioteca comparten el mismo motor. El binding Python usa la biblioteca compartida cuando está disponible y puede recurrir al ejecutable para operaciones de texto. No es un servidor ni un motor distribuido; el directorio de datos debe tener un solo proceso escritor a la vez.

## Requisitos e instalación

Necesitas Rust estable (1.74 o posterior), Cargo y Python 3.9 o posterior si vas a usar el binding. La primera compilación descarga `clap` desde crates.io.

```sh
git clone https://github.com/grvdo/kv.rs.git
cd kv.rs
cargo test --locked
cargo build --release
```

Para instalar el comando en tu entorno de Cargo:

```sh
cargo install --path .
```

No hay archivo `.env` que configurar. kv.rs crea el directorio de datos cuando hace falta; por defecto usa `./kv-rs-data`. Puedes cambiarlo con `--path` o con `KV_RS_PATH`.

## Actualización desde una versión anterior

El formato del WAL no cambió. Si ya tienes datos, cierra todos los procesos que usen la base, haz una copia del directorio y trabaja sobre esa copia. Si hubo un cierre inesperado o quedaron archivos `.bak` o `.tmp`, abre y cierra la base con la versión anterior antes de copiarla, para que esa versión complete la recuperación. En la copia, renombra el archivo `.wal` principal a `kv-rs.wal` y abre ese directorio con `--path` o `KV_RS_PATH`. No sobrescribas un WAL existente ni abras la base nueva antes de renombrar el archivo.

Si tienes scripts existentes, actualiza el comando a `kv-rs`, el import a `from kv_rs import KvStore` y las variables de entorno a `KV_RS_PATH`, `KV_RS_BIN` y `KV_RS_LIB` según corresponda. Los consumidores directos de la ABI C deben volver a enlazar con la biblioteca nueva y usar los símbolos `kv_rs_*`.

## Uso

Guarda, consulta y elimina datos desde la terminal:

```sh
kv-rs --path ./datos set saludo "hola mundo"
kv-rs --path ./datos get saludo
kv-rs --path ./datos scan
kv-rs --path ./datos compact
```

También puedes ejecutar el binario sin instalarlo usando Cargo:

```sh
cargo run --release -- --path ./datos set saludo "hola mundo"
cargo run --release -- --path ./datos get saludo
```

Para Python, la biblioteca compartida se genera con `cargo build --release`. El módulo de binding está en `bindings/`:

```sh
PYTHONPATH=bindings python3 - <<'PY'
from kv_rs import KvStore

with KvStore("./datos") as db:
    db.set("saludo", "hola mundo")
    print(db.get_str("saludo"))
    print(db.stats())
PY
```

La API Python acepta claves y valores en `str` o `bytes` con el backend `ctypes`. El backend `cli` es práctico para texto; no conserva bytes arbitrarios. Para elegirlo explícitamente, usa `KvStore(path, backend="ctypes")` o `KvStore(path, backend="cli")`.

## Estructura

```text
.
├── .github/workflows/ci.yml  # CI: fmt, clippy, pruebas y humo de Python
├── src/                      # motor, WAL, CLI y ABI C
├── bindings/kv_rs.py         # binding Python
├── tests/                    # integración, recuperación y concurrencia
├── docs/wal-format.md        # formato persistente del WAL
├── LICENSE
├── Cargo.toml
└── README.md
```

## Pruebas

```sh
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --locked
python3 -m compileall -q bindings tests
python3 tests/python_smoke.py
```

`tests/python_smoke.py` requiere compilar antes el proyecto con `cargo build --release`. Las pruebas de integración usan directorios temporales y no tocan `./kv-rs-data`.
