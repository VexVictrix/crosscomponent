//! Top-level re-exports of imports.
//!
//! A component may export something it imported, unchanged:
//! `(export "f" (func $imported))` or `(export "ns:pkg/i" (instance $imported))`.
//! Composition tools such as `wac` emit these. wasmtime-environ's translator
//! rejects them ("reexport of an imported function"), and they need no code
//! anyway: the export *is* whatever satisfied the import.
//!
//! [`strip`] removes them from the binary before translation and records
//! them as [`Reexport`]s, which the linker resolves to the import's provider
//! at instantiation.
//!
//! Removing an export shifts the indices of items defined after it, so only
//! re-exports in the trailing run of export sections are removed (where
//! components put their exports), and later exports' indices are adjusted.

use std::borrow::Cow;

use wasm_encoder::reencode::{ReencodeComponent, RoundtripReencoder};
use wasmparser::{
    BinaryReader, ComponentAlias, ComponentExternalKind, ComponentImport, ComponentInstance,
    ComponentTypeRef, SectionLimited,
};

use crate::shared::error::{Error, Result};

/// An export that is an import passed through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reexport {
    /// Export `name` is function `func` of import `import` (`func` is empty
    /// when the import is itself a function; nested paths use `/`).
    Func {
        name: String,
        import: String,
        func: String,
    },
    /// Export `name` is the whole imported instance `import`.
    Instance { name: String, import: String },
}

#[derive(Clone, Debug)]
enum Origin {
    /// Not an import.
    Local,
    /// Import `import`, then `path` inside it.
    Imported { import: String, path: Vec<String> },
}

impl Origin {
    fn child(&self, name: &str) -> Origin {
        match self {
            Origin::Local => Origin::Local,
            Origin::Imported { import, path } => {
                let mut path = path.clone();
                path.push(name.to_string());
                Origin::Imported {
                    import: import.clone(),
                    path,
                }
            }
        }
    }
}

const SECTION_CUSTOM: u8 = 0;
const SECTION_INSTANCE: u8 = 5;
const SECTION_ALIAS: u8 = 6;
const SECTION_CANON: u8 = 8;
const SECTION_IMPORT: u8 = 10;
const SECTION_EXPORT: u8 = 11;

struct Section {
    id: u8,
    /// Whole section, id byte included.
    start: usize,
    /// Payload.
    data: std::ops::Range<usize>,
}

fn sections(bytes: &[u8]) -> Result<Vec<Section>> {
    let bad = |e: wasmparser::BinaryReaderError| Error::InvalidComponent(e.to_string());
    let mut r = BinaryReader::new(bytes, 0);
    r.read_bytes(8).map_err(bad)?; // magic + version + layer
    let mut out = Vec::new();
    while !r.eof() {
        let start = r.current_position();
        let id = r.read_u8().map_err(bad)?;
        let len = r.read_var_u32().map_err(bad)? as usize;
        let at = r.current_position();
        r.read_bytes(len).map_err(bad)?;
        out.push(Section {
            id,
            start,
            data: at..at + len,
        });
    }
    Ok(out)
}

fn reader<'a, T: wasmparser::FromReader<'a>>(
    bytes: &'a [u8],
    s: &Section,
) -> Result<SectionLimited<'a, T>> {
    SectionLimited::new(BinaryReader::new(
        &bytes[s.data.clone()],
        s.data.start as u64,
    ))
    .map_err(|e| Error::InvalidComponent(e.to_string()))
}

fn bad(e: wasmparser::BinaryReaderError) -> Error {
    Error::InvalidComponent(e.to_string())
}

/// Remove top-level re-exports of imports. Returns the bytes unchanged
/// (borrowed) when there are none, which is the common case.
pub fn strip(bytes: &[u8]) -> Result<(Cow<'_, [u8]>, Vec<Reexport>)> {
    // Only components (layer 1) have component sections.
    if bytes.len() < 8 || bytes[6..8] != [1, 0] {
        return Ok((Cow::Borrowed(bytes), Vec::new()));
    }
    let secs = sections(bytes)?;
    // The trailing run of export (and custom) sections.
    let tail = secs
        .iter()
        .rposition(|s| s.id != SECTION_EXPORT && s.id != SECTION_CUSTOM)
        .map_or(0, |i| i + 1);

    let mut funcs: Vec<Origin> = Vec::new();
    let mut instances: Vec<Origin> = Vec::new();
    let mut found = Vec::new();
    // Per tail export section: rebuilt bytes, if anything was removed.
    let mut rebuilt: Vec<Option<Vec<u8>>> = vec![None; secs.len()];
    // Old index → new index after removals, per space.
    let (mut func_map, mut inst_map): (Vec<Option<u32>>, Vec<Option<u32>>) = (vec![], vec![]);
    let (mut func_removed, mut inst_removed) = (0u32, 0u32);

    for (si, s) in secs.iter().enumerate() {
        match s.id {
            SECTION_IMPORT => {
                for imp in reader::<ComponentImport>(bytes, s)? {
                    let imp = imp.map_err(bad)?;
                    let origin = Origin::Imported {
                        import: imp.name.name.to_string(),
                        path: vec![],
                    };
                    match imp.ty {
                        ComponentTypeRef::Func(_) => funcs.push(origin),
                        ComponentTypeRef::Instance(_) => instances.push(origin),
                        _ => {}
                    }
                }
            }
            SECTION_ALIAS => {
                for a in reader::<ComponentAlias>(bytes, s)? {
                    if let ComponentAlias::InstanceExport {
                        kind,
                        instance_index,
                        name,
                    } = a.map_err(bad)?
                    {
                        let o = instances
                            .get(instance_index as usize)
                            .map_or(Origin::Local, |i| i.child(name));
                        match kind {
                            ComponentExternalKind::Func => funcs.push(o),
                            ComponentExternalKind::Instance => instances.push(o),
                            _ => {}
                        }
                    }
                }
            }
            SECTION_CANON => {
                for c in reader::<wasmparser::CanonicalFunction>(bytes, s)? {
                    if let wasmparser::CanonicalFunction::Lift { .. } = c.map_err(bad)? {
                        funcs.push(Origin::Local);
                    }
                }
            }
            SECTION_INSTANCE => {
                for i in reader::<ComponentInstance>(bytes, s)? {
                    i.map_err(bad)?;
                    instances.push(Origin::Local);
                }
            }
            SECTION_EXPORT => {
                let in_tail = si >= tail;
                let mut out = wasm_encoder::ComponentExportSection::new();
                let mut changed = false;
                for e in reader::<wasmparser::ComponentExport>(bytes, s)? {
                    let e = e.map_err(bad)?;
                    let (space, map, removed) = match e.kind {
                        ComponentExternalKind::Func => {
                            (&mut funcs, &mut func_map, &mut func_removed)
                        }
                        ComponentExternalKind::Instance => {
                            (&mut instances, &mut inst_map, &mut inst_removed)
                        }
                        _ => {
                            if in_tail {
                                write_export(&mut out, &e, e.index)?;
                            }
                            continue;
                        }
                    };
                    let origin = space
                        .get(e.index as usize)
                        .cloned()
                        .unwrap_or(Origin::Local);
                    // Existing items keep their index unless something
                    // before them was removed.
                    while map.len() < space.len() {
                        let i = map.len() as u32;
                        map.push(Some(i - *removed));
                    }
                    let reexport = match (&origin, e.kind) {
                        (Origin::Imported { import, path }, ComponentExternalKind::Func) => {
                            Some(Reexport::Func {
                                name: e.name.name.to_string(),
                                import: import.clone(),
                                func: path.join("/"),
                            })
                        }
                        (Origin::Imported { import, path }, ComponentExternalKind::Instance)
                            if path.is_empty() =>
                        {
                            Some(Reexport::Instance {
                                name: e.name.name.to_string(),
                                import: import.clone(),
                            })
                        }
                        _ => None,
                    };
                    space.push(origin);
                    match reexport {
                        Some(r) if in_tail => {
                            found.push(r);
                            map.push(None);
                            *removed += 1;
                            changed = true;
                        }
                        Some(_) => {
                            return Err(Error::Unimplemented(
                                "a re-exported import followed by other definitions",
                            ));
                        }
                        None => {
                            let new_index = map
                                .get(e.index as usize)
                                .copied()
                                .flatten()
                                .ok_or_else(|| {
                                    Error::Unimplemented("re-exporting a re-exported import")
                                })?;
                            map.push(Some(map.len() as u32 - *removed));
                            if new_index != e.index {
                                changed = true;
                            }
                            if in_tail {
                                write_export(&mut out, &e, new_index)?;
                            }
                        }
                    }
                }
                if changed && in_tail {
                    use wasm_encoder::Encode;
                    let mut buf = Vec::new();
                    out.encode(&mut buf);
                    rebuilt[si] = Some(buf);
                }
            }
            _ => {}
        }
    }

    if found.is_empty() {
        return Ok((Cow::Borrowed(bytes), Vec::new()));
    }
    let first = rebuilt.iter().position(Option::is_some).expect("changed");
    let mut out = bytes[..secs[first].start].to_vec();
    for (s, r) in secs.iter().zip(&rebuilt).skip(first) {
        match r {
            // `Encode` for a section writes its size and payload.
            Some(sized) => {
                out.push(SECTION_EXPORT);
                out.extend_from_slice(sized);
            }
            None => {
                let end = s.data.end;
                out.extend_from_slice(&bytes[s.start..end]);
            }
        }
    }
    Ok((Cow::Owned(out), found))
}

fn write_export(
    out: &mut wasm_encoder::ComponentExportSection,
    e: &wasmparser::ComponentExport,
    index: u32,
) -> Result<()> {
    let kind = RoundtripReencoder.component_export_kind(e.kind);
    let ty =
        e.ty.map(|t| RoundtripReencoder.component_type_ref(t))
            .transpose()
            .map_err(|err| Error::InvalidComponent(format!("{err:?}")))?;
    let name = wasm_encoder::ComponentExternName {
        name: Cow::Borrowed(e.name.name),
        implements: e.name.implements.map(Cow::Borrowed),
        version_suffix: e.name.version_suffix.map(Cow::Borrowed),
        external_id: e.name.external_id.map(Cow::Borrowed),
    };
    out.export(name, kind, index, ty);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASS_THROUGH: &str = r#"
    (component
      (import "my:host/log@1.0.0" (instance $log (export "write" (func (param "m" string)))))
      (import "ping" (func $ping (result u32)))
      (alias export $log "write" (func $write))
      (core module $m (func (export "two") (result i32) i32.const 2))
      (core instance $i (instantiate $m))
      (func $two (result u32) (canon lift (core func $i "two")))
      (export "ping" (func $ping))
      (export $t "two" (func $two))
      (export "write" (func $write))
      (export "my:host/log@1.0.0" (instance $log))
      (export "two-again" (func $t)))
    "#;

    #[test]
    fn strips_reexports_and_renumbers() {
        let wasm = wat::parse_str(PASS_THROUGH).unwrap();
        let (out, found) = strip(&wasm).unwrap();
        assert_eq!(
            found,
            [
                Reexport::Func {
                    name: "ping".into(),
                    import: "ping".into(),
                    func: "".into()
                },
                Reexport::Func {
                    name: "write".into(),
                    import: "my:host/log@1.0.0".into(),
                    func: "write".into()
                },
                Reexport::Instance {
                    name: "my:host/log@1.0.0".into(),
                    import: "my:host/log@1.0.0".into()
                },
            ]
        );
        // Still valid: `two-again` now points at `two`'s renumbered index.
        let features = wasmparser::WasmFeatures::default() | super::super::required_features();
        wasmparser::Validator::new_with_features(features)
            .validate_all(&out)
            .unwrap();
        assert_eq!(export_names(&out), ["two", "two-again"]);
        // And nothing is left to strip.
        assert!(strip(&out).unwrap().1.is_empty());
    }

    fn export_names(bytes: &[u8]) -> Vec<String> {
        let mut names = Vec::new();
        for s in sections(bytes).unwrap() {
            if s.id == SECTION_EXPORT {
                for e in reader::<wasmparser::ComponentExport>(bytes, &s).unwrap() {
                    names.push(e.unwrap().name.name.to_string());
                }
            }
        }
        names
    }

    #[test]
    fn leaves_ordinary_components_alone() {
        let wasm = wat::parse_str(
            r#"(component
                 (core module $m (func (export "f") (result i32) i32.const 1))
                 (core instance $i (instantiate $m))
                 (func (export "f") (result u32) (canon lift (core func $i "f"))))"#,
        )
        .unwrap();
        let (out, found) = strip(&wasm).unwrap();
        assert!(found.is_empty());
        assert!(matches!(out, Cow::Borrowed(_)));
    }
}
