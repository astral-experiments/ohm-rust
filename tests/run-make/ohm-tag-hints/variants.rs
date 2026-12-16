#[repr(u8)]
#[derive(Clone, Copy)]
pub enum Tag {
    First,
    Old = 32,
    #[cfg(any(added, crossed))]
    New,
    #[cfg(crossed)]
    NextGroup = 36,
}

pub fn latest() -> Tag {
    #[cfg(crossed)]
    return Tag::NextGroup;
    #[cfg(all(added, not(crossed)))]
    return Tag::New;
    #[cfg(not(any(added, crossed)))]
    return Tag::Old;
}
