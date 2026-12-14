//! CRC-32 IEEE 802.3 en Rust puro (sin dependencias externas).
//!
//! Polinomio reflejado `0xEDB88320`, estado inicial `0xFFFFFFFF`, xor-out
//! `0xFFFFFFFF`: compatible con zlib/gzip/PNG. kv.rs lo usa para verificar
//! la integridad de cada registro del WAL (ver `SPEC.md` §4).

const POLY: u32 = 0xEDB8_8320;

/// Tabla de 256 entradas generada en tiempo de compilación.
const fn make_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut c = i as u32;
        let mut bit = 0;
        while bit < 8 {
            c = if c & 1 != 0 { POLY ^ (c >> 1) } else { c >> 1 };
            bit += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
}

static TABLE: [u32; 256] = make_table();

/// Avanza el CRC incremental: empezar con `state = 0`; el resultado de una
/// llamada se pasa como `state` de la siguiente para procesar un stream
/// por trozos (`update(update(0, a), b) == crc32(a ++ b)`).
pub fn update(state: u32, data: &[u8]) -> u32 {
    let mut c = !state;
    for &byte in data {
        c = TABLE[((c ^ byte as u32) & 0xFF) as usize] ^ (c >> 8);
    }
    !c
}

/// CRC-32 de un buffer completo.
pub fn crc32(data: &[u8]) -> u32 {
    update(0, data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vectores_conocidos() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0x0000_0000);
        assert_eq!(
            crc32(b"The quick brown fox jumps over the lazy dog"),
            0x414F_A339
        );
    }

    #[test]
    fn procesamiento_incremental_equivalente() {
        let a = b"koan";
        let b = b"kv-wal-record";
        let mut joined = a.to_vec();
        joined.extend_from_slice(b);
        assert_eq!(update(update(0, a), b), crc32(&joined));
    }
}
