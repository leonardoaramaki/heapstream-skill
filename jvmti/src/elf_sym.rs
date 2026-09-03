//! libart.so symbol resolver for LSPlant.
//!
//! LSPlant needs the addresses of a few dozen internal ART functions, most of
//! which are not exported. Production `libart.so` is stripped, but Android
//! keeps a MiniDebugInfo section (`.gnu_debugdata`: an xz-compressed ELF
//! holding only `.symtab`/`.strtab`), which is what debuggerd uses for
//! symbolised tombstones. We read the on-disk library, merge `.dynsym`,
//! `.symtab` (if any) and the MiniDebugInfo symtab, and rebase every value by
//! the load bias observed in `/proc/self/maps`.
//!
//! Built once on the first PROBE_ADD; a few thousand entries, sorted, so the
//! prefix lookups LSPlant does at init are binary searches.

use goblin::elf::{program_header::PT_LOAD, Elf};
use std::collections::HashMap;
use std::sync::OnceLock;

pub struct ArtSymbols {
    /// Sorted by name for prefix lookups.
    sorted: Vec<(String, usize)>,
    exact: HashMap<String, usize>,
    pub path: String,
    pub bias: usize,
}

static SYMBOLS: OnceLock<Result<ArtSymbols, String>> = OnceLock::new();

pub fn art_symbols() -> Result<&'static ArtSymbols, String> {
    SYMBOLS
        .get_or_init(|| ArtSymbols::load().map_err(|e| format!("libart symbols: {e}")))
        .as_ref()
        .map_err(|e| e.clone())
}

/// (path, lowest mapping start with file offset 0) for libart.so.
fn find_libart_mapping() -> Result<(String, usize), String> {
    let maps = std::fs::read_to_string("/proc/self/maps").map_err(|e| e.to_string())?;
    let mut best: Option<(String, usize)> = None;
    for line in maps.lines() {
        // start-end perms offset dev inode path
        let mut it = line.split_whitespace();
        let (Some(range), Some(_perms), Some(offset)) = (it.next(), it.next(), it.next()) else {
            continue;
        };
        let _dev = it.next();
        let _inode = it.next();
        let Some(path) = it.next() else { continue };
        if !path.ends_with("/libart.so") {
            continue;
        }
        if offset != "00000000" && offset != "0" {
            continue;
        }
        let Some(start_hex) = range.split('-').next() else { continue };
        let Ok(start) = usize::from_str_radix(start_hex, 16) else { continue };
        match &best {
            Some((_, s)) if *s <= start => {}
            _ => best = Some((path.to_string(), start)),
        }
    }
    best.ok_or_else(|| "libart.so not found in /proc/self/maps".to_string())
}

impl ArtSymbols {
    fn load() -> Result<Self, String> {
        let (path, map_start) = find_libart_mapping()?;
        let bytes = std::fs::read(&path).map_err(|e| format!("read {path}: {e}"))?;
        let elf = Elf::parse(&bytes).map_err(|e| format!("parse {path}: {e}"))?;

        // Load bias = mapping start of the first PT_LOAD minus its p_vaddr.
        let first_load = elf
            .program_headers
            .iter()
            .find(|ph| ph.p_type == PT_LOAD && ph.p_offset == 0)
            .or_else(|| elf.program_headers.iter().find(|ph| ph.p_type == PT_LOAD))
            .ok_or("no PT_LOAD segment")?;
        let bias = map_start.wrapping_sub(first_load.p_vaddr as usize);

        let mut exact: HashMap<String, usize> = HashMap::with_capacity(8192);
        let mut add = |name: &str, value: u64| {
            if value == 0 || name.is_empty() {
                return;
            }
            exact
                .entry(name.to_string())
                .or_insert(bias.wrapping_add(value as usize));
        };

        for sym in elf.dynsyms.iter() {
            if let Some(name) = elf.dynstrtab.get_at(sym.st_name) {
                if sym.is_function() || sym.st_type() == goblin::elf::sym::STT_OBJECT {
                    add(name, sym.st_value);
                }
            }
        }
        for sym in elf.syms.iter() {
            if let Some(name) = elf.strtab.get_at(sym.st_name) {
                if sym.is_function() || sym.st_type() == goblin::elf::sym::STT_OBJECT {
                    add(name, sym.st_value);
                }
            }
        }

        // MiniDebugInfo: .gnu_debugdata is an xz stream wrapping a tiny ELF
        // whose .symtab carries the stripped symbols.
        if let Some(sh) = elf
            .section_headers
            .iter()
            .find(|sh| elf.shdr_strtab.get_at(sh.sh_name) == Some(".gnu_debugdata"))
        {
            let start = sh.sh_offset as usize;
            let end = start.saturating_add(sh.sh_size as usize).min(bytes.len());
            if start < end {
                let mut input = std::io::Cursor::new(&bytes[start..end]);
                let mut inner: Vec<u8> = Vec::with_capacity((sh.sh_size as usize) * 8);
                if lzma_rs::xz_decompress(&mut input, &mut inner).is_ok() {
                    if let Ok(mini) = Elf::parse(&inner) {
                        for sym in mini.syms.iter() {
                            if let Some(name) = mini.strtab.get_at(sym.st_name) {
                                if sym.is_function()
                                    || sym.st_type() == goblin::elf::sym::STT_OBJECT
                                {
                                    add(name, sym.st_value);
                                }
                            }
                        }
                    }
                }
            }
        }

        if exact.is_empty() {
            return Err(format!("no symbols found in {path}"));
        }
        let mut sorted: Vec<(String, usize)> =
            exact.iter().map(|(k, v)| (k.clone(), *v)).collect();
        sorted.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        Ok(ArtSymbols { sorted, exact, path, bias })
    }

    pub fn len(&self) -> usize {
        self.exact.len()
    }

    pub fn resolve(&self, name: &str) -> Option<usize> {
        self.exact.get(name).copied()
    }

    /// First symbol (in name order) starting with `prefix`.
    pub fn resolve_prefix(&self, prefix: &str) -> Option<usize> {
        let i = self.sorted.partition_point(|(n, _)| n.as_str() < prefix);
        self.sorted
            .get(i)
            .filter(|(n, _)| n.starts_with(prefix))
            .map(|(_, a)| *a)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake(names: &[(&str, usize)]) -> ArtSymbols {
        let exact: HashMap<String, usize> =
            names.iter().map(|(n, a)| (n.to_string(), *a)).collect();
        let mut sorted: Vec<(String, usize)> =
            exact.iter().map(|(k, v)| (k.clone(), *v)).collect();
        sorted.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        ArtSymbols { sorted, exact, path: String::new(), bias: 0 }
    }

    #[test]
    fn prefix_lookup_returns_first_match_in_name_order() {
        let s = fake(&[("_ZN3art3Foo", 1), ("_ZN3art3Bar", 2), ("_ZN3art4Baz", 3), ("other", 9)]);
        assert_eq!(s.resolve_prefix("_ZN3art3"), Some(2)); // Bar < Foo
        assert_eq!(s.resolve_prefix("_ZN3art4"), Some(3));
        assert_eq!(s.resolve_prefix("_ZN3art9"), None);
        assert_eq!(s.resolve_prefix("zzz"), None);
        assert_eq!(s.resolve("other"), Some(9));
        assert_eq!(s.resolve("missing"), None);
    }
}
