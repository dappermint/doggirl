/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use std::sync::{Arc, OnceLock};

struct PathData {
    parsed: crate::svg::ParsedPath,
    serialized: OnceLock<Vec<u16>>,
    committed_nonzero: OnceLock<Arc<crate::layout::fragment_tree::CommittedSvgPath>>,
    committed_evenodd: OnceLock<Arc<crate::layout::fragment_tree::CommittedSvgPath>>,
}

/// Shared parsed path instructions, with serialization produced only when requested.
#[repr(C)]
pub struct CssPath {
    // One owned Arc<PathData>, or zero for non-path shapes.
    raw: usize,
}

impl CssPath {
    pub(crate) fn new(mut parsed: crate::svg::ParsedPath) -> Self {
        // NB: CSS paths previously passed through serialization before geometry consumed
        //     them. Preserve its finite-number clamping without serializing and reparsing.
        parsed.normalize_for_serialization();
        Self {
            raw: Arc::into_raw(Arc::new(PathData {
                parsed,
                serialized: OnceLock::new(),
                committed_nonzero: OnceLock::new(),
                committed_evenodd: OnceLock::new(),
            })) as usize,
        }
    }

    pub(crate) fn none() -> Self {
        Self { raw: 0 }
    }

    fn data(&self) -> &PathData {
        assert_ne!(self.raw, 0);
        unsafe { &*(self.raw as *const PathData) }
    }

    pub(crate) fn parsed(&self) -> Option<&crate::svg::ParsedPath> {
        (self.raw != 0).then(|| &self.data().parsed)
    }

    pub(crate) fn units(&self) -> &[u16] {
        if self.raw == 0 {
            return &[];
        }
        let data = self.data();
        data.serialized.get_or_init(|| data.parsed.serialize_utf16())
    }

    /// Hash the path consistently with `PartialEq`, without serializing it.
    pub(crate) fn write_content_hash(&self, hasher: &mut impl std::hash::Hasher) {
        if self.raw == 0 {
            hasher.write_u8(0);
            return;
        }
        hasher.write_u8(1);
        self.data().parsed.write_content_hash(hasher);
    }

    pub(crate) fn committed_svg_path(
        &self,
        fill_rule: libgfx_rust::WindingRule,
    ) -> Arc<crate::layout::fragment_tree::CommittedSvgPath> {
        if self.raw == 0 {
            return Arc::new(crate::layout::fragment_tree::CommittedSvgPath::new(
                libgfx_rust::path::Path::new(),
            ));
        }
        let data = self.data();
        match fill_rule {
            libgfx_rust::WindingRule::Nonzero => Arc::clone(data.committed_nonzero.get_or_init(|| {
                let mut path = data.parsed.to_gfx_path();
                path.set_fill_rule(libgfx_rust::WindingRule::Nonzero);
                Arc::new(crate::layout::fragment_tree::CommittedSvgPath::new(path))
            })),
            libgfx_rust::WindingRule::EvenOdd => Arc::clone(data.committed_evenodd.get_or_init(|| {
                let mut path = data
                    .committed_nonzero
                    .get()
                    .map_or_else(|| data.parsed.to_gfx_path(), |nz| nz.as_path().clone());
                path.set_fill_rule(libgfx_rust::WindingRule::EvenOdd);
                Arc::new(crate::layout::fragment_tree::CommittedSvgPath::new(path))
            })),
        }
    }

    pub(crate) fn as_gfx_path(&self) -> &libgfx_rust::path::Path {
        let data = self.data();
        data.committed_nonzero
            .get_or_init(|| {
                let mut path = data.parsed.to_gfx_path();
                path.set_fill_rule(libgfx_rust::WindingRule::Nonzero);
                Arc::new(crate::layout::fragment_tree::CommittedSvgPath::new(path))
            })
            .as_path()
    }

    pub(crate) fn to_gfx_path(&self) -> libgfx_rust::path::Path {
        if self.raw == 0 {
            return libgfx_rust::path::Path::new();
        }
        self.as_gfx_path().clone()
    }
}

impl Clone for CssPath {
    fn clone(&self) -> Self {
        if self.raw != 0 {
            unsafe { Arc::increment_strong_count(self.raw as *const PathData) };
        }
        Self { raw: self.raw }
    }
}

impl Drop for CssPath {
    fn drop(&mut self) {
        if self.raw != 0 {
            unsafe { Arc::decrement_strong_count(self.raw as *const PathData) };
        }
    }
}

impl PartialEq for CssPath {
    fn eq(&self, other: &Self) -> bool {
        self.raw == other.raw || (self.raw != 0 && other.raw != 0 && self.data().parsed == other.data().parsed)
    }
}

impl std::fmt::Debug for CssPath {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.units().fmt(formatter)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shares_parsed_instructions_and_lazy_utf16_serialization() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<PathData>();
        let source: Vec<_> = "M0 0 L30 40 Z".encode_utf16().collect();
        let path = CssPath::new(crate::svg::parse_utf16_path(&source, false).unwrap());
        let shared = path.clone();
        assert_eq!(path.raw, shared.raw);
        assert!(path.data().serialized.get().is_none());
        assert_eq!(path.data().parsed, shared.data().parsed);
        assert_eq!(path.units(), "M 0 0 L 30 40 Z".encode_utf16().collect::<Vec<_>>());
        assert_eq!(path.units().as_ptr(), shared.units().as_ptr());
        drop(path);
        assert_eq!(shared.units(), "M 0 0 L 30 40 Z".encode_utf16().collect::<Vec<_>>());
    }

    #[test]
    fn preserves_serialized_number_normalization_without_reparsing() {
        let source: Vec<_> = "M1e40 -1e40 C1e40 -0 0 1e40 3 4 A1e40 2 1e40 0 1 5 6"
            .encode_utf16()
            .collect();
        let parsed = crate::svg::parse_utf16_path(&source, false).unwrap();
        let previous = crate::svg::parse_utf16_path(&parsed.serialize_utf16(), false).unwrap();
        let path = CssPath::new(parsed);
        assert_eq!(path.data().parsed, previous);
        assert!(path.data().serialized.get().is_none());
        let shared = path.clone();
        let serialized = std::thread::spawn(move || shared.units().to_vec()).join().unwrap();
        assert_eq!(path.units(), serialized);
    }

    #[test]
    fn caches_committed_svg_path_per_fill_rule() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<PathData>();
        let source: Vec<_> = "M0 0 L30 40 L60 0 Z".encode_utf16().collect();
        let path = CssPath::new(crate::svg::parse_utf16_path(&source, false).unwrap());
        let shared = path.clone();

        let nz1 = path.committed_svg_path(libgfx_rust::WindingRule::Nonzero);
        let nz2 = shared.committed_svg_path(libgfx_rust::WindingRule::Nonzero);
        assert!(Arc::ptr_eq(&nz1, &nz2));

        let eo1 = path.committed_svg_path(libgfx_rust::WindingRule::EvenOdd);
        let eo2 = shared.committed_svg_path(libgfx_rust::WindingRule::EvenOdd);
        assert!(Arc::ptr_eq(&eo1, &eo2));
        assert!(!Arc::ptr_eq(&nz1, &eo1));

        let expected = path.data().parsed.to_gfx_path();
        assert_eq!(path.to_gfx_path(), expected);
        assert_eq!(nz1.as_path(), &expected);
    }
}
