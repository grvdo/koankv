"""kv.rs — binding Python.

Dos backends equivalentes (ver SPEC.md §9.3):

* ``ctypes`` (preferido): carga la librería compartida producida por
  ``cdylib`` — ``target/{debug,release}/kv_rs_core.dll``
  (Windows), ``libkv_rs_core.so`` (Linux) o ``libkv_rs_core.dylib``
  (macOS). Soporta claves y valores binarios arbitrarios.

* ``cli``: invoca el binario ``kv-rs`` con ``subprocess`` usando el contrato
  de salida de.

Selección de backend::

    KvStore(backend="auto")   # librería si existe; si no, binario (defecto)
    KvStore(backend="ctypes")
    KvStore(backend="cli")
    KV_RS_LIB=/ruta/libkv_rs_core.so   # fuerza ctypes
    KV_RS_BIN=/ruta/kv-rs         # fuerza cli

Ejemplo::

    from kv_rs import KvStore

    with KvStore("./mis-datos") as db:
        db.set("saludo", "hola mundo")
        print(db.get_str("saludo"))
        db.delete("saludo")

Requiere ``cargo build`` si aún no se ha compilado.
"""

from __future__ import annotations

import ctypes
import os
import platform
import subprocess
from pathlib import Path
from typing import Optional, Union

__all__ = ["KvStore", "KvStoreError", "KvStoreUnavailable"]

KeyLike = Union[str, bytes, bytearray]

_REPO_ROOT = Path(__file__).resolve().parent.parent


class KvStoreError(RuntimeError):
    """Error de operación del motor."""


class KvStoreUnavailable(KvStoreError):
    """No se encontró ni la librería compartida ni el binario."""


def _library_names() -> list:
    # La cdylib se llama kv_rs_core para no colisionar con el binario `kv-rs`.
    system = platform.system()
    if system == "Windows":
        return ["kv_rs_core.dll"]
    if system == "Darwin":
        return ["libkv_rs_core.dylib"]
    return ["libkv_rs_core.so"]


def _binary_name() -> str:
    return "kv-rs.exe" if os.name == "nt" else "kv-rs"


def _find_library() -> Optional[Path]:
    """Busca la cdylib en target/{debug,release} o usa KV_RS_LIB."""
    env = os.environ.get("KV_RS_LIB")
    if env:
        return Path(env)
    for directory in (_REPO_ROOT / "target" / "debug", _REPO_ROOT / "target" / "release"):
        for name in _library_names():
            candidate = directory / name
            if candidate.exists():
                return candidate
    return None


def _find_binary() -> Optional[Path]:
    """Busca el binario en target/{debug,release} o usa KV_RS_BIN."""
    env = os.environ.get("KV_RS_BIN")
    if env:
        return Path(env)
    for directory in (_REPO_ROOT / "target" / "debug", _REPO_ROOT / "target" / "release"):
        candidate = directory / _binary_name()
        if candidate.exists():
            return candidate
    return None


def _parse_stats(text: str) -> dict:
    """Parsea líneas `clave=valor` del CLI / FFI."""
    out = {}
    for line in text.splitlines():
        if "=" not in line:
            continue
        key, _, value = line.partition("=")
        key, value = key.strip(), value.strip()
        if value in ("true", "false"):
            out[key] = value == "true"
        else:
            try:
                out[key] = int(value)
            except ValueError:
                out[key] = value
    return out


def _encode(value: KeyLike) -> bytes:
    if isinstance(value, bytes):
        return value
    if isinstance(value, bytearray):
        return bytes(value)
    return str(value).encode("utf-8")


class _CtypesBackend:
    """Habla directo con la cdylib vía la ABI C de src/ffi.rs."""

    def __init__(self, library: Path, data_path: str):
        lib = ctypes.CDLL(str(library))
        lib.kv_rs_open.argtypes = [ctypes.c_char_p]
        lib.kv_rs_open.restype = ctypes.c_void_p
        lib.kv_rs_set.argtypes = [
            ctypes.c_void_p,
            ctypes.c_char_p,
            ctypes.c_size_t,
            ctypes.c_char_p,
            ctypes.c_size_t,
        ]
        lib.kv_rs_set.restype = ctypes.c_int
        lib.kv_rs_get.argtypes = [
            ctypes.c_void_p,
            ctypes.c_char_p,
            ctypes.c_size_t,
            ctypes.POINTER(ctypes.c_void_p),
            ctypes.POINTER(ctypes.c_size_t),
        ]
        lib.kv_rs_get.restype = ctypes.c_int
        lib.kv_rs_del.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_size_t]
        lib.kv_rs_del.restype = ctypes.c_int
        lib.kv_rs_compact.argtypes = [ctypes.c_void_p] + [ctypes.POINTER(ctypes.c_uint64)] * 3
        lib.kv_rs_compact.restype = ctypes.c_int
        lib.kv_rs_count.argtypes = [ctypes.c_void_p]
        lib.kv_rs_count.restype = ctypes.c_size_t
        lib.kv_rs_stats.argtypes = [ctypes.c_void_p]
        lib.kv_rs_stats.restype = ctypes.c_void_p
        lib.kv_rs_free.argtypes = [ctypes.c_void_p, ctypes.c_size_t]
        lib.kv_rs_free_string.argtypes = [ctypes.c_void_p]
        lib.kv_rs_close.argtypes = [ctypes.c_void_p]

        self._lib = lib
        self._db = lib.kv_rs_open(str(data_path).encode("utf-8"))
        if not self._db:
            raise KvStoreError(f"kv_rs_open falló para {data_path!r}")

    def set(self, key: bytes, value: bytes) -> None:
        rc = self._lib.kv_rs_set(self._db, key, len(key), value, len(value))
        if rc != 0:
            raise KvStoreError(f"set falló (rc={rc})")

    def get(self, key: bytes) -> Optional[bytes]:
        out = ctypes.c_void_p()
        length = ctypes.c_size_t()
        rc = self._lib.kv_rs_get(
            self._db, key, len(key), ctypes.byref(out), ctypes.byref(length)
        )
        if rc == 1:
            return None
        if rc != 0:
            raise KvStoreError(f"get falló (rc={rc})")
        try:
            return ctypes.string_at(out.value, length.value)
        finally:
            self._lib.kv_rs_free(out, length.value)

    def delete(self, key: bytes) -> bool:
        rc = self._lib.kv_rs_del(self._db, key, len(key))
        if rc == 0:
            return True
        if rc == 1:
            return False
        raise KvStoreError(f"del falló (rc={rc})")

    def compact(self) -> dict:
        keys, before, after = (ctypes.c_uint64() for _ in range(3))
        rc = self._lib.kv_rs_compact(
            self._db, ctypes.byref(keys), ctypes.byref(before), ctypes.byref(after)
        )
        if rc != 0:
            raise KvStoreError(f"compact falló (rc={rc})")
        return {"keys": keys.value, "bytes_before": before.value, "bytes_after": after.value}

    def stats(self) -> dict:
        raw = self._lib.kv_rs_stats(self._db)
        if not raw:
            raise KvStoreError("stats falló")
        try:
            text = ctypes.string_at(raw).decode("utf-8")
        finally:
            self._lib.kv_rs_free_string(raw)
        return _parse_stats(text)

    def close(self) -> None:
        if self._db:
            self._lib.kv_rs_close(self._db)
            self._db = None


class _CliBackend:
    """Invoca el binario `kv-rs` con subprocess (contrato."""

    def __init__(self, binary: Optional[Path], data_path: str):
        self._bin = str(binary) if binary else _binary_name()  # cae al PATH
        self._data = str(data_path)
        self._run("stats")  # probe: falla temprano si el binario no existe

    def _run(self, *args: str) -> subprocess.CompletedProcess:
        return subprocess.run(
            [self._bin, "--path", self._data, *args],
            capture_output=True,
            text=True,
            encoding="utf-8",
        )

    def _fail(self, action: str, result: subprocess.CompletedProcess):
        raise KvStoreError(result.stderr.strip() or f"{action} terminó con rc={result.returncode}")

    def set(self, key: bytes, value: bytes) -> None:
        r = self._run("set", key.decode("utf-8", "surrogateescape"),
                      value.decode("utf-8", "surrogateescape"))
        if r.returncode != 0:
            self._fail("set", r)

    def get(self, key: bytes) -> Optional[bytes]:
        r = self._run("get", key.decode("utf-8", "surrogateescape"))
        if r.returncode == 1:
            return None
        if r.returncode != 0:
            self._fail("get", r)
            return r.stdout.rstrip("\r\n").encode("utf-8")

    def delete(self, key: bytes) -> bool:
        r = self._run("del", key.decode("utf-8", "surrogateescape"))
        if r.returncode == 0:
            return True
        if r.returncode == 1:
            return False
        self._fail("del", r)
        return False  # inalcanzable; satisface al analizador

    def compact(self) -> dict:
        r = self._run("compact")
        if r.returncode != 0:
            self._fail("compact", r)
        data = _parse_stats(r.stdout)
        return {
            "keys": data.get("keys", 0),
            "bytes_before": data.get("bytes_before", 0),
            "bytes_after": data.get("bytes_after", 0),
        }

    def stats(self) -> dict:
        r = self._run("stats")
        if r.returncode != 0:
            self._fail("stats", r)
        return _parse_stats(r.stdout)

    def close(self) -> None:
        pass  # cada subprocess es autocontenido


class KvStore:
    """Almacén clave-valor embebido kv.rs.

    Args:
        path: directorio de datos (crea ``kv-rs.wal`` dentro).
        backend: "auto" (defecto), "ctypes" o "cli".
        binary: ruta explícita al binario (equivale a KV_RS_BIN).
        library: ruta explícita a la librería compartida (equivale a KV_RS_LIB).
    """

    def __init__(
        self,
        path: Union[str, Path] = "kv-rs-data",
        *,
        backend: str = "auto",
        binary: Optional[Path] = None,
        library: Optional[Path] = None,
    ) -> None:
        self.path = str(path)
        self._backend = None
        self.backend_name: Optional[str] = None
        errors = []

        lib_env = os.environ.get("KV_RS_LIB")
        bin_env = os.environ.get("KV_RS_BIN")

        def try_ctypes(lib_path: Optional[Path]) -> bool:
            if lib_path is None:
                return False
            try:
                self._backend = _CtypesBackend(lib_path, self.path)
                self.backend_name = "ctypes"
                return True
            except (OSError, KvStoreError) as exc:
                errors.append(f"ctypes({lib_path}): {exc}")
                return False

        def try_cli(exe_path: Optional[Path]) -> bool:
            try:
                self._backend = _CliBackend(exe_path, self.path)
                self.backend_name = "cli"
                return True
            except (OSError, KvStoreError) as exc:
                errors.append(f"cli({exe_path or 'kv-rs (PATH)'}): {exc}")
                return False

        if library is not None or lib_env:
            ok = try_ctypes(Path(library or lib_env))
        elif binary is not None or bin_env:
            ok = try_cli(Path(binary or bin_env))
        elif backend == "ctypes":
            ok = try_ctypes(_find_library())
        elif backend == "cli":
            ok = try_cli(_find_binary())
        else:  # auto: librería primero, binario después
            ok = try_ctypes(_find_library()) or try_cli(_find_binary())

        if not ok:
            raise KvStoreUnavailable(
                "No se encontró la librería compartida ni el binario de kv.rs. "
                "Compila primero con `cargo build`, o define KV_RS_LIB / KV_RS_BIN. "
                + ("Detalle: " + "; ".join(errors) if errors else "")
            )

    def _require(self):
        if self._backend is None:
            raise KvStoreError("el store está cerrado")
        return self._backend

    def set(self, key: KeyLike, value: KeyLike) -> None:
        """Crea o sobrescribe ``key = value`` (str o bytes)."""
        self._require().set(_encode(key), _encode(value))

    def get(self, key: KeyLike) -> Optional[bytes]:
        """Devuelve el valor como ``bytes`` o ``None`` si no existe."""
        return self._require().get(_encode(key))

    def get_str(self, key: KeyLike) -> Optional[str]:
        """Como `get`, decodificando UTF-8 (None si no existe)."""
        value = self.get(key)
        return None if value is None else value.decode("utf-8", "replace")

    def delete(self, key: KeyLike) -> bool:
        """Elimina ``key``; False si no existía."""
        return self._require().delete(_encode(key))

    def compact(self) -> dict:
        """Compacta el WAL. Devuelve ``{"keys", "bytes_before", "bytes_after"}``."""
        return self._require().compact()

    def stats(self) -> dict:
        """Estadísticas del motor (mismas claves que `kv-rs stats`)."""
        return self._require().stats()

    def count(self) -> int:
        """Número de claves vivas."""
        return int(self.stats().get("keys", 0))

    def __len__(self) -> int:
        return self.count()

    def __contains__(self, key: KeyLike) -> bool:
        return self.get(key) is not None

    def close(self) -> None:
        """Libera el store (idempotente)."""
        if self._backend is not None:
            self._backend.close()
            self._backend = None

    def __enter__(self) -> "kv.rs":
        return self

    def __exit__(self, *exc) -> bool:
        self.close()
        return False

    def __del__(self):
        try:
            self.close()
        except Exception:
            pass

    def __repr__(self) -> str:
        state = "cerrado" if self._backend is None else f"backend={self.backend_name}"
        return f"KvStore(path={self.path!r}, {state})"


if __name__ == "__main__":
    import tempfile

    with tempfile.TemporaryDirectory(prefix="kv-rs-demo-") as tmp:
        with KvStore(Path(tmp) / "demo") as db:
            db.set("saludo", "hola mundo")
            print("backend        →", db.backend_name)
            print("get saludo     →", db.get_str("saludo"))
            db.set("contador", "1")
            print("len()          →", len(db))
            print("compact()      →", db.compact())
            print("delete saludo  →", db.delete("saludo"))
            print("get saludo     →", db.get_str("saludo"))
            print("stats keys     →", db.stats()["keys"])
    print("Demo OK")
