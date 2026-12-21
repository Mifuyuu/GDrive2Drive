//! Puts the app's icon into the program, for File Explorer, shortcuts and the list of apps. Windows
//! takes it from a compiled resource file, which is written here from the .ico.

use std::path::PathBuf;
use std::{env, fs};

const ICON: &str = "assets/icon.ico";

fn main() {
    println!("cargo:rerun-if-changed={ICON}");
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc") {
        return;
    }
    let icon = fs::read(ICON).expect("the icon");
    let res = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("icon.res");
    fs::write(&res, resources(&icon)).expect("the resource file");
    // The linker takes a .res file as it takes objects.
    println!("cargo:rustc-link-arg-bins={}", res.display());
}

/// A .res file with each image of the icon, and the group that lists them as icon 1.
fn resources(icon: &[u8]) -> Vec<u8> {
    let word = |at: usize| u16::from_le_bytes([icon[at], icon[at + 1]]);
    let dword = |at: usize| u32::from_le_bytes(icon[at..at + 4].try_into().unwrap());
    let count = word(4);
    assert!(word(2) == 1 && count > 0, "{ICON} is not an icon");
    // An empty resource comes first, as the format wants.
    let mut out = resource(0, 0, 0, &[]);
    let mut group = [0, 0, 1, 0].to_vec();
    group.extend(count.to_le_bytes());
    for i in 0..count {
        let entry = 6 + 16 * usize::from(i);
        let (size, offset) = (dword(entry + 8) as usize, dword(entry + 12) as usize);
        out.extend(resource(3, i + 1, 0x1010, &icon[offset..offset + size]));
        // The same entry, with the number of the image in place of where it is in the file.
        group.extend(&icon[entry..entry + 12]);
        group.extend((i + 1).to_le_bytes());
    }
    out.extend(resource(14, 1, 0x1030, &group));
    out
}

/// One resource, named and typed by numbers, padded to four bytes.
fn resource(kind: u16, name: u16, flags: u16, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend((data.len() as u32).to_le_bytes());
    out.extend(32u32.to_le_bytes());
    for number in [kind, name] {
        out.extend([0xFFFF, number].iter().flat_map(|half: &u16| half.to_le_bytes()));
    }
    out.extend(0u32.to_le_bytes());
    out.extend(flags.to_le_bytes());
    out.extend(0u16.to_le_bytes());
    out.extend([0; 8]);
    out.extend(data);
    out.resize(out.len().next_multiple_of(4), 0);
    out
}
