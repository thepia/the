//! Static manifest sniffer (behind the `sniff` feature; SPEC-0009 `CAP3`, the WORK-0073 identify layer).
//! Reads a provider binary's embedded [`crate::manifest`] section **without executing it**, using the
//! pure-Rust `object` crate (cross-format: Mach-O / ELF). Portable and secret-free, so it lives in
//! `the`/`tractor` (IMPL4); the **trust** decision about what it returns (is this binary signed by an
//! allowed identity) is the proprietary host layer's job, not this module's.

use std::io;
use std::path::Path;

use object::read::macho::{FatArch, MachOFatFile32, MachOFatFile64};
use object::{FileKind, Object, ObjectSection};

use crate::manifest::{ELF_SECTION, Manifest};

/// Read and parse the thepia manifest embedded in the binary at `path`, without running it. Handles a
/// macOS **universal (fat)** binary by searching each arch slice (thepia ships universal binaries).
/// `Ok(None)` is a parseable binary that carries no thepia manifest (i.e. not a thepia daemon); `Err`
/// is an unreadable/unparseable file or a malformed manifest section.
pub fn read_manifest(path: &Path) -> io::Result<Option<Manifest>> {
    let data = std::fs::read(path)?;
    read_manifest_bytes(&data)
}

/// As [`read_manifest`], but over an in-memory binary image. Host-independent: it parses the bytes,
/// so an ELF is read on a macOS host and a Mach-O on a Linux host just the same (the `object` crate is
/// a pure parser). This is the seam the cross-format test drives.
pub fn read_manifest_bytes(data: &[u8]) -> io::Result<Option<Manifest>> {
    let slices = thin_slices(data).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("not a parseable binary: {e}"),
        )
    })?;
    for slice in slices {
        let Ok(file) = object::File::parse(slice) else {
            continue;
        };
        if let Some(bytes) = manifest_section(&file) {
            return Manifest::parse(&bytes)
                .map(Some)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()));
        }
    }
    Ok(None)
}

/// The thin object byte-slices to search: the whole buffer for a thin Mach-O/ELF, or each arch's slice
/// for a macOS universal (fat) binary.
fn thin_slices(data: &[u8]) -> Result<Vec<&[u8]>, object::Error> {
    match FileKind::parse(data)? {
        FileKind::MachOFat32 => Ok(MachOFatFile32::parse(data)?
            .arches()
            .iter()
            .filter_map(|a| a.data(data).ok())
            .collect()),
        FileKind::MachOFat64 => Ok(MachOFatFile64::parse(data)?
            .arches()
            .iter()
            .filter_map(|a| a.data(data).ok())
            .collect()),
        _ => Ok(vec![data]),
    }
}

/// Find the thepia manifest section's bytes cross-format: Mach-O `__THEPIA,__manifest` or the ELF
/// note-style section.
fn manifest_section(file: &object::File) -> Option<Vec<u8>> {
    for sect in file.sections() {
        let name = sect.name().unwrap_or("");
        let seg = sect.segment_name().ok().flatten().unwrap_or("");
        if (seg == "__THEPIA" && name == "__manifest") || name == ELF_SECTION {
            return sect.data().ok().map(|d| d.to_vec());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    // Embed a manifest in THIS test binary so the sniffer can read it back from our own exe, proving
    // the embed macro -> on-disk section -> static sniff loop end to end, no execution of a target.
    crate::embed_manifest!(["sniff-self-test"]);

    #[test]
    fn reads_the_manifest_embedded_in_our_own_binary() {
        let exe = std::env::current_exe().expect("current exe");
        let got = read_manifest(&exe)
            .expect("sniff ok")
            .expect("a manifest is present");
        assert_eq!(got, Manifest::new(["sniff-self-test"]));
    }

    #[test]
    fn a_binary_with_no_manifest_section_is_none() {
        // A real binary that carries no thepia section: the system `/bin/sh` (present on macOS + Linux;
        // macOS's is a universal/fat Mach-O, which exercises the fat path too).
        let sh = std::path::Path::new("/bin/sh");
        if sh.exists() {
            assert_eq!(read_manifest(sh).expect("parse /bin/sh"), None);
        }
    }

    /// Prove the sniffer reads BOTH an ELF (Linux) and a Mach-O (macOS) regardless of the host it runs
    /// on, by synthesizing each format (via the `object` writer) with the manifest section and reading
    /// it back. This validates the Linux format on a macOS dev box (and vice versa in CI).
    #[test]
    fn reads_both_elf_and_macho_regardless_of_host() {
        use object::write::{Object, StandardSection};
        use object::{Architecture, BinaryFormat, Endianness, SectionKind};

        let manifest = Manifest::new(["cross"]);
        let body = manifest.to_section_bytes();

        for (fmt, seg, name) in [
            (
                BinaryFormat::Elf,
                Vec::new(),
                crate::manifest::ELF_SECTION.as_bytes().to_vec(),
            ),
            (
                BinaryFormat::MachO,
                b"__THEPIA".to_vec(),
                b"__manifest".to_vec(),
            ),
        ] {
            let mut obj = Object::new(fmt, Architecture::X86_64, Endianness::Little);
            // A placeholder text section so the object is well-formed, then our manifest section.
            let _ = obj.section_id(StandardSection::Text);
            let sec = obj.add_section(seg, name, SectionKind::ReadOnlyData);
            obj.append_section_data(sec, &body, 1);
            let image = obj.write().expect("write synthetic object");

            let got = read_manifest_bytes(&image)
                .unwrap_or_else(|e| panic!("sniff {fmt:?}: {e}"))
                .unwrap_or_else(|| panic!("no manifest found in synthetic {fmt:?}"));
            assert_eq!(got, manifest, "format {fmt:?}");
        }
    }
}
