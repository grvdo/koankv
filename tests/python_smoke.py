from pathlib import Path
import sys
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "bindings"))
from kv_rs import KvStore


def main() -> None:
    with tempfile.TemporaryDirectory(prefix="kv-rs-smoke-") as tmp:
        with KvStore(Path(tmp) / "data") as db:
            db.set("saludo", "hola mundo")
            assert db.get_str("saludo") == "hola mundo"
            assert db.get("ausente") is None
            assert len(db) == 1
            assert db.delete("saludo") is True
            assert db.get("saludo") is None
            db.set("persistente", "sí")
            db.compact()
        with KvStore(Path(tmp) / "data") as db:
            assert db.get_str("persistente") == "sí"


if __name__ == "__main__":
    main()
