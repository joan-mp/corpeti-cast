//! Manual check against a real TV: `cargo run -p corpeti-dlna --example dlna_play -- <file> [tv-ip]`.

use corpeti_dlna::{DEFAULT_MEDIA_PORT, MediaCaster, MediaSource, discover};
use std::time::Duration;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let file = args.next().expect("usage: dlna_play <file> [tv-ip]");
    let want_ip = args.next();
    let renderers = discover(Duration::from_secs(3)).await?;
    for r in &renderers {
        println!("found {} at {} ({})", r.name, r.ip, r.av_transport_url);
    }
    let r = renderers
        .into_iter()
        .find(|r| want_ip.as_deref().is_none_or(|ip| r.ip.to_string() == ip))
        .expect("no renderer");
    let caster = MediaCaster::new(DEFAULT_MEDIA_PORT).await?;
    caster
        .play(r, MediaSource::open(std::path::Path::new(&file))?)
        .await?;
    for _ in 0..12 {
        tokio::time::sleep(Duration::from_secs(2)).await;
        println!("{:?}", caster.status().await);
    }
    caster.stop().await?;
    Ok(())
}
