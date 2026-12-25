//! Builds the XKB text keymap Wayland clients expect from the X server's own key tables,
//! so the user's layout carries over without libxkbcommon.
use std::fmt::Write;

const MODS: [&str; 8] = ["Shift", "Lock", "Control", "Mod1", "Mod2", "Mod3", "Mod4", "Mod5"];

/// `syms` holds `per` keysyms for each keycode from `min`; `mods` holds 8 rows of keycodes.
pub fn build(min: u8, per: usize, syms: &[u32], mods: &[u8]) -> String {
    let codes: Vec<(u32, &[u32])> = syms.chunks(per.max(1)).enumerate().map(|(i, s)| (min as u32 + i as u32, s))
        .filter(|(_, s)| s.iter().any(|&k| k != 0)).collect();
    let mut o = String::from("xkb_keymap {\nxkb_keycodes \"frameweave\" {\nminimum = 8;\nmaximum = 255;\n");
    for (c, _) in &codes { let _ = writeln!(o, "<K{c}> = {c};"); }
    o += "};\nxkb_types \"frameweave\" {\n\
type \"ONE_LEVEL\" { modifiers = none; map[none] = Level1; level_name[Level1] = \"Any\"; };\n\
type \"TWO_LEVEL\" { modifiers = Shift; map[Shift] = Level2; level_name[Level1] = \"Base\"; level_name[Level2] = \"Shift\"; };\n\
type \"ALPHABETIC\" { modifiers = Shift+Lock; map[Shift] = Level2; map[Lock] = Level2; level_name[Level1] = \"Base\"; level_name[Level2] = \"Caps\"; };\n\
type \"KEYPAD\" { modifiers = Shift+Mod2; map[Mod2] = Level2; map[Shift] = Level2; level_name[Level1] = \"Base\"; level_name[Level2] = \"Number\"; };\n\
type \"FOUR_LEVEL\" { modifiers = Shift+Mod5; map[Shift] = Level2; map[Mod5] = Level3; map[Shift+Mod5] = Level4; level_name[Level1] = \"Base\"; level_name[Level2] = \"Shift\"; level_name[Level3] = \"Alt Base\"; level_name[Level4] = \"Shift Alt\"; };\n\
type \"FOUR_LEVEL_ALPHABETIC\" { modifiers = Shift+Lock+Mod5; map[Shift] = Level2; map[Lock] = Level2; map[Mod5] = Level3; map[Shift+Mod5] = Level4; map[Lock+Mod5] = Level4; map[Shift+Lock+Mod5] = Level3; level_name[Level1] = \"Base\"; level_name[Level2] = \"Shift\"; level_name[Level3] = \"Alt Base\"; level_name[Level4] = \"Shift Alt\"; };\n\
};\nxkb_compatibility \"frameweave\" {\n\
interpret Any+AnyOf(all) { action = SetMods(modifiers=modMapMods,clearLocks); };\n\
interpret Caps_Lock+AnyOf(all) { action = LockMods(modifiers=Lock); };\n\
interpret Num_Lock+AnyOf(all) { action = LockMods(modifiers=modMapMods); };\n\
};\nxkb_symbols \"frameweave\" {\n";
    for (c, s) in &codes {
        // Core layout order: group 1 levels 1-2, group 2 levels 1-2, then levels 3-4 of each.
        let g1 = group(s, [0, 1, 4, 5]);
        let g2 = group(s, [2, 3, 6, 7]);
        let _ = write!(o, "key <K{c}> {{ ");
        let _ = write!(o, "type[group1] = \"{}\", symbols[group1] = [ {} ]", type_of(&g1), list(&g1));
        if !g2.is_empty() && g2 != g1 { let _ = write!(o, ", type[group2] = \"{}\", symbols[group2] = [ {} ]", type_of(&g2), list(&g2)); }
        o += " };\n";
    }
    let known = |c: u8| codes.iter().any(|(k, _)| *k == c as u32);
    for (row, name) in mods.chunks((mods.len() / 8).max(1)).zip(MODS) {
        let keys: Vec<String> = row.iter().filter(|c| **c != 0 && known(**c)).map(|c| format!("<K{c}>")).collect();
        if !keys.is_empty() { let _ = writeln!(o, "modifier_map {name} {{ {} }};", keys.join(", ")); }
    }
    o + "};\n};\n"
}

fn group(s: &[u32], idx: [usize; 4]) -> Vec<u32> {
    let mut v: Vec<u32> = idx.iter().map(|&i| s.get(i).copied().unwrap_or(0)).collect();
    while v.last() == Some(&0) { v.pop(); }
    if v.len() == 1 && upper(v[0]) != v[0] { v.push(upper(v[0])); }
    if v.len() == 3 { v.push(0); }
    if v.len() == 2 && v[0] == v[1] { v.pop(); }
    v
}

fn upper(k: u32) -> u32 {
    match k { 0x61..=0x7a | 0xe0..=0xf6 | 0xf8..=0xfe => k - 32, 0x6c0..=0x6df => k + 32, _ => k }
}

fn type_of(v: &[u32]) -> &'static str {
    let alpha = v.len() >= 2 && v[0] != v[1] && (upper(v[0]) == v[1] || unicode_case(v[0], v[1]));
    let keypad = v.iter().take(2).any(|k| (0xff80..=0xffbd).contains(k));
    match (v.len(), alpha, keypad) {
        (0 | 1, ..) => "ONE_LEVEL",
        (2, true, _) => "ALPHABETIC",
        (2, _, true) => "KEYPAD",
        (2, ..) => "TWO_LEVEL",
        (_, true, _) => "FOUR_LEVEL_ALPHABETIC",
        _ => "FOUR_LEVEL",
    }
}

fn unicode_case(a: u32, b: u32) -> bool {
    let f = |k: u32| (k & 0xff000000 == 0x01000000).then(|| char::from_u32(k & 0xffffff)).flatten();
    matches!((f(a), f(b)), (Some(a), Some(b)) if a.to_uppercase().eq(std::iter::once(b)))
}

fn list(v: &[u32]) -> String { v.iter().map(|k| if *k == 0 { "NoSymbol".into() } else { format!("0x{k:x}") }).collect::<Vec<_>>().join(", ") }

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn picks_types() {
        assert_eq!(type_of(&group(&[0x61], [0, 1, 4, 5])), "ALPHABETIC");
        assert_eq!(type_of(&group(&[0x31, 0x21], [0, 1, 4, 5])), "TWO_LEVEL");
        assert_eq!(type_of(&group(&[0xff0d, 0], [0, 1, 4, 5])), "ONE_LEVEL");
        assert_eq!(type_of(&group(&[0xff95, 0xffb7], [0, 1, 4, 5])), "KEYPAD");
        assert_eq!(type_of(&group(&[0x65, 0x45, 0, 0, 0x20ac], [0, 1, 4, 5])), "FOUR_LEVEL_ALPHABETIC");
    }
}
