#![crate_type = "lib"]

async fn discover(n: u64) -> Result<u64, ()> {
    Ok(n)
}

#[rustfmt::skip]
pub async fn get() -> u64 {
    let state = std::sync::Arc::new(0);
    let output = match discover(1)
        .await
    {
        Ok(n) => n,
        Err(()) => return 0,
    };
    output + *state
}
