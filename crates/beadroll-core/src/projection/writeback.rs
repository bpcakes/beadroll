use crate::id::EventId;
use crate::state::{MissingTexts, TextPlace};

use super::{Encoded, Projection, sum};

/// ```compile_fail,E0499
/// use beadroll_core::projection::Projection;
/// fn change_while_writing(projection: &mut Projection) {
///     let write = projection.prepare_rewrite(0).unwrap();
///     projection.state_mut().write_texts_anew();
///     write.written();
/// }
/// ```
/// ```compile_fail,E0624
/// use beadroll_core::projection::Projection;
/// fn acknowledge_other(source: &Projection, other: &mut Projection) {
///     let (_, places) = source.encode(0);
///     other.placed(&places);
/// }
/// ```
#[derive(Debug)]
#[must_use = "persist both parts before acknowledging, or drop without acknowledging"]
pub struct Writeback<'a> {
    projection: &'a mut Projection,
    encoded: Encoded,
    places: Vec<(EventId, TextPlace)>,
    generation: [u8; 16],
}

impl Projection {
    pub fn prepare_append(&mut self, texts_at: u64) -> Option<Writeback<'_>> {
        let generation = self.state.texts_file()?;
        Some(self.prepare_writeback(texts_at, generation))
    }

    pub fn prepare_rewrite(&mut self, texts_at: u64) -> Result<Writeback<'_>, MissingTexts> {
        self.state.hydrated()?;
        self.state.write_texts_anew();
        let (encoded, places) = self.encode(texts_at);
        let generation = sum(&encoded.texts);
        Ok(Writeback {
            projection: self,
            encoded,
            places,
            generation,
        })
    }

    fn prepare_writeback(&mut self, texts_at: u64, generation: [u8; 16]) -> Writeback<'_> {
        let (encoded, places) = self.encode(texts_at);
        Writeback {
            projection: self,
            encoded,
            places,
            generation,
        }
    }
}

impl Writeback<'_> {
    pub fn encoded(&self) -> &Encoded {
        &self.encoded
    }

    pub fn generation(&self) -> [u8; 16] {
        self.generation
    }

    pub fn written(self) {
        self.projection.placed(&self.places);
        self.projection.state.set_texts_file(Some(self.generation));
    }
}
