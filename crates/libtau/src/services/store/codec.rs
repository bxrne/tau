//! Binary encode/decode contract shared by on-disk formats (`Sstable`'s runs
//! and manifest).
//!
//! This trait is distinct from [`crate::services::store::wal::Codec`], the WAL's
//! text-line codec. The two formats are unrelated (binary against text), so
//! they stay separate traits in separate modules.

use std::io::{self, Read, Write};

/// Trait for binary encoding and decoding of values.
pub trait Codec: Sized {
    /// Write `self` in little-endian binary form.
    ///
    /// # Errors
    ///
    /// Returns the error of the underlying writer.
    fn write_encoded<W: Write>(&self, writer: &mut W) -> io::Result<()>;

    /// Read one value in little-endian binary form.
    ///
    /// # Errors
    ///
    /// Returns the error of the underlying reader, or
    /// [`io::ErrorKind::UnexpectedEof`] when the input is too short.
    fn read_encoded<R: Read>(reader: &mut R) -> io::Result<Self>;
}

macro_rules! impl_codec_native {
    ($($t:ty),+) => {
        $(impl Codec for $t {
            fn write_encoded<W: Write>(&self, writer: &mut W) -> io::Result<()> {
                writer.write_all(&self.to_le_bytes())
            }

            fn read_encoded<R: Read>(reader: &mut R) -> io::Result<Self> {
                let mut buf = [0u8; ::core::mem::size_of::<$t>()];
                reader.read_exact(&mut buf)?;
                Ok(<$t>::from_le_bytes(buf))
            }
        })+
    };
}

impl_codec_native!(i8, i16, i32, i64, i128, u8, u16, u32, u64, u128, f32, f64);

impl Codec for bool {
    fn write_encoded<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        writer.write_all(&[u8::from(*self)])
    }

    fn read_encoded<R: Read>(reader: &mut R) -> io::Result<Self> {
        let mut buf = [0u8; 1];
        reader.read_exact(&mut buf)?;
        let [byte] = buf;
        Ok(byte != 0)
    }
}
