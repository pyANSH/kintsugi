//! A fingerprint of the state, to compare replicas. Not cryptographic.
use postcard::ser_flavors::Flavor;
use serde::Serialize;

/// 64-bit FNV-1a as a sink for the serialiser, so hashing the state never copies it.
struct Fnv1a(u64);

impl Flavor for Fnv1a {
    type Output = u64;

    fn try_push(&mut self, byte: u8) -> postcard::Result<()> {
        self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01B3);
        Ok(())
    }

    fn finalize(self) -> postcard::Result<u64> {
        Ok(self.0)
    }
}

pub fn fnv1a<T: Serialize>(value: &T) -> u64 {
    postcard::serialize_with_flavor(value, Fnv1a(0xCBF2_9CE4_8422_2325))
        .expect("plain data and a sink that never fails")
}

#[cfg(test)]
mod tests {
    use super::fnv1a;

    #[test]
    fn matches_the_published_vectors() {
        // Tuples of bytes serialise to exactly those bytes.
        assert_eq!(fnv1a(&()), 0xCBF2_9CE4_8422_2325);
        assert_eq!(fnv1a(&(b'a',)), 0xAF63_DC4C_8601_EC8C);
        assert_eq!(fnv1a(&(b'f', b'o', b'o', b'b', b'a', b'r')), 0x8594_4171_F739_67E8);
    }
}
