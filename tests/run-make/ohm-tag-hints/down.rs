use variants::Tag;

#[unsafe(no_mangle)]
#[inline(never)]
pub fn forward(value: Tag) -> Tag {
    value
}

#[unsafe(no_mangle)]
#[inline(never)]
pub fn read(value: &Option<Tag>) -> Option<Tag> {
    *value
}

fn main() {
    assert!(read(&None).is_none());
    println!("{}", forward(read(&Some(variants::latest())).unwrap()) as u8);
}
