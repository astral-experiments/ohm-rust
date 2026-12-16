use variants::Tag;

// The "added" revision's precise bound is 34. The stored hint alone permits 36.
#[unsafe(no_mangle)]
pub fn lookup(items: &[u8; 34], tag: Tag) -> u8 {
    items[tag as usize]
}
