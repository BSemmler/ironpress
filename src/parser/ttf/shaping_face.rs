//! The shaping view a parsed font owns over its own bytes.

use std::fmt;
use std::sync::{Arc, RwLock};

/// Shape plans kept per face. A face sees only a handful of direction, script,
/// language and feature combinations, so this stays small; the cap only guards
/// against unusual documents.
const MAX_CACHED_PLANS: usize = 32;

/// A `harfrust::Font` built over a parsed font's bytes, plus the shape plans
/// built for it.
///
/// Building the font parses its shaping tables and harfrust caches the layout
/// data inside it, so shaping a run only wraps it in a `ShaperFont`. Layout
/// shapes every run at least twice — once to measure, again to paint — which
/// is why the parsed font keeps this value instead of rebuilding it per run.
///
/// Shaping without a plan makes harfrust compile one on every call, resolving
/// the face's OpenType features and lookups for the run's direction, script,
/// language and user features. A document shapes thousands of runs in the same
/// few configurations, so each plan is built once and reused. Plans live with
/// their face, so a plan can never be applied to a different face.
pub(crate) struct ShapingFace {
    font: harfrust::Font,
    bytes: usize,
    plans: RwLock<Vec<(PlanKey, Arc<harfrust::ShapePlan>)>>,
}

/// Everything a shape plan depends on besides the face
#[derive(PartialEq)]
struct PlanKey {
    direction: harfrust::Direction,
    script: Option<harfrust::Script>,
    language: Option<harfrust::Language>,
    features: Vec<harfrust::Feature>,
}

impl ShapingFace {
    /// Build the shaping font for `face_index` within `data`.
    ///
    /// `None` means harfrust rejected the bytes. Shaping then declines the run
    /// rather than substituting another face.
    pub(crate) fn parse(data: Arc<Vec<u8>>, face_index: u32) -> Option<Self> {
        let bytes = data.len();
        let blob: Arc<dyn AsRef<[u8]> + Send + Sync> = data;
        let font = harfrust::Font::new(blob, face_index)?;
        Some(Self {
            font,
            bytes,
            plans: RwLock::default(),
        })
    }

    /// The shaping font.
    pub(crate) fn font(&self) -> &harfrust::Font {
        &self.font
    }

    /// Shapes `buffer` exactly as `harfrust::shape` would without a plan,
    /// reusing this face's plan for the buffer's direction, script, language
    /// and `features`.
    pub(crate) fn shape(
        &self,
        features: &[harfrust::Feature],
        buffer: &mut harfrust::Buffer,
    ) -> Result<(), harfrust::ShapeError> {
        let shaper = harfrust::ShaperFont::new(&self.font);
        let options = harfrust::ShapeOptions::new().features(features);
        let direction = buffer.direction();
        // harfrust cannot plan for an unset direction and reports it as an
        // error; let it do so rather than building a plan here
        if direction == harfrust::Direction::Invalid {
            return harfrust::shape(&shaper, buffer, options);
        }
        let plan = self.plan(PlanKey {
            direction,
            script: buffer.script(),
            language: buffer.language().cloned(),
            features: features.to_vec(),
        });
        harfrust::shape(&shaper, buffer, options.plan(Some(&plan)))
    }

    fn plan(&self, key: PlanKey) -> Arc<harfrust::ShapePlan> {
        let cached = |plans: &[(PlanKey, Arc<harfrust::ShapePlan>)], key: &PlanKey| {
            plans
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, plan)| Arc::clone(plan))
        };
        if let Some(plan) = cached(&self.plans.read().unwrap_or_else(|e| e.into_inner()), &key) {
            return plan;
        }
        // The same construction `harfrust::shape` performs when given no plan
        let plan = Arc::new(harfrust::ShapePlan::new(
            &self.font,
            key.direction,
            key.script,
            key.language.as_ref(),
            &key.features,
        ));
        let mut plans = self.plans.write().unwrap_or_else(|e| e.into_inner());
        // Another thread may have built the same plan meanwhile; keep the first
        if let Some(existing) = cached(&plans, &key) {
            return existing;
        }
        if plans.len() < MAX_CACHED_PLANS {
            plans.push((key, Arc::clone(&plan)));
        }
        plan
    }
}

impl fmt::Debug for ShapingFace {
    /// Dumping the parsed tables would bury the surrounding font. The buffer
    /// size is the part that identifies which face a font is carrying.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ShapingFace")
            .field("bytes", &self.bytes)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::ShapingFace;
    use std::sync::Arc;

    fn liberation_sans() -> ShapingFace {
        let bytes = include_bytes!("../../../assets/LiberationSans-Regular.ttf").to_vec();
        ShapingFace::parse(Arc::new(bytes), 0).expect("Liberation Sans parses")
    }

    type Shaped = Vec<(u32, u32, i32, i32, i32, i32)>;

    fn buffer(text: &str, direction: Option<harfrust::Direction>) -> harfrust::Buffer {
        let mut buffer = harfrust::Buffer::new();
        buffer.push_str(text);
        buffer.guess_segment_properties();
        if let Some(direction) = direction {
            buffer.set_direction(direction);
        }
        buffer
    }

    fn glyphs(buffer: &harfrust::Buffer) -> Shaped {
        buffer
            .glyph_infos()
            .iter()
            .zip(buffer.glyph_positions())
            .map(|(info, pos)| {
                (
                    info.glyph_id,
                    info.cluster,
                    pos.x_advance,
                    pos.y_advance,
                    pos.x_offset,
                    pos.y_offset,
                )
            })
            .collect()
    }

    #[test]
    fn cached_plans_shape_exactly_like_unplanned_shaping() {
        let face = liberation_sans();
        let no_ligatures = [
            harfrust::Feature::new(harfrust::Tag::new(b"liga"), 0, ..),
            harfrust::Feature::new(harfrust::Tag::new(b"clig"), 0, ..),
        ];
        let no_kerning = [harfrust::Feature::new(harfrust::Tag::new(b"kern"), 0, ..)];
        let cases: [(&str, &[harfrust::Feature], Option<harfrust::Direction>); 6] = [
            ("Hello", &[], None),
            ("fi ffl Wave AV To", &[], None),
            ("fi ffl Wave AV To", &no_ligatures, None),
            ("AV To", &no_kerning, None),
            ("שלום עולם", &[], None),
            ("AB", &[], Some(harfrust::Direction::TopToBottom)),
        ];
        // Twice over, so the second pass shapes with plans from the cache
        for _ in 0..2 {
            for (text, features, direction) in cases {
                let mut expected = buffer(text, direction);
                let shaper = harfrust::ShaperFont::new(face.font());
                let options = harfrust::ShapeOptions::new().features(features);
                harfrust::shape(&shaper, &mut expected, options).expect("shapes");

                let mut actual = buffer(text, direction);
                face.shape(features, &mut actual).expect("shapes");

                assert_eq!(glyphs(&actual), glyphs(&expected), "{text:?}");
            }
        }
        // One plan per distinct direction, script and feature combination
        let plans = face.plans.read().expect("lock").len();
        assert_eq!(plans, 5);
    }

    #[test]
    fn an_unset_direction_is_an_error_not_a_cached_plan() {
        let face = liberation_sans();
        let mut buffer = harfrust::Buffer::new();
        buffer.push_str("Hello");
        assert!(face.shape(&[], &mut buffer).is_err());
        assert!(face.plans.read().expect("lock").is_empty());
    }
}
