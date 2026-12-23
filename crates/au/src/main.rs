//! `au` binary entry point.

fn main() -> anyhow::Result<()> {
    au_app::run()?;
    Ok(())
}
