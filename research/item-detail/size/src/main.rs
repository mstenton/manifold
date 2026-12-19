use std::hint::black_box;
fn main() {
    let p: String = std::env::args().nth(1).unwrap_or_default();
    // baseline: what Manifold's walk already links (ignore, serde_json, libc)
    let w = ignore::WalkBuilder::new(&p).build().count();
    let v: serde_json::Value = serde_json::json!({"p": p, "n": w});
    println!("{v} {}", unsafe { libc::getpid() });
    #[cfg(feature = "mime_guess")] println!("{:?}", mime_guess::from_path(black_box(&p)).first_raw());
    #[cfg(feature = "xdg-mime")] println!("{}", xdg_mime::SharedMimeInfo::new().guess_mime_type().path(black_box(std::path::Path::new(&p))).guess().mime_type());
    #[cfg(feature = "tree_magic_mini")] println!("{:?}", tree_magic_mini::from_filepath(black_box(std::path::Path::new(&p))));
    #[cfg(feature = "infer")] println!("{:?}", infer::get_from_path(black_box(&p)).ok().flatten().map(|t| t.mime_type()));
    #[cfg(feature = "file-format")] println!("{:?}", file_format::FileFormat::from_file(black_box(&p)).map(|f| f.short_name().map(String::from)));
    #[cfg(feature = "magic")] { let c = magic::Cookie::open(magic::cookie::Flags::MIME_TYPE).unwrap().load(&Default::default()).unwrap(); println!("{:?}", c.file(black_box(&p))); }
    #[cfg(feature = "lofty")] { use lofty::prelude::*; println!("{:?}", lofty::read_from_path(black_box(&p)).map(|t| t.properties().duration())); }
    #[cfg(feature = "imagesize")] println!("{:?}", imagesize::size(black_box(&p)).map(|s| s.width));
    #[cfg(feature = "kamadak-exif")] println!("{:?}", std::fs::File::open(&p).ok().and_then(|f| exif::Reader::new().read_from_container(&mut std::io::BufReader::new(f)).ok()).map(|e| e.fields().count()));
    #[cfg(feature = "image")] println!("{:?}", image::open(black_box(&p)).map(|i| i.thumbnail(128, 128).width()));
    #[cfg(feature = "freedesktop-icons")] println!("{:?}", freedesktop_icons::lookup(black_box(&p)).with_size(48).find());
    #[cfg(feature = "freedesktop-desktop-entry")] println!("{:?}", freedesktop_desktop_entry::DesktopEntry::from_path(std::path::PathBuf::from(&p), Some(&["en"])).map(|e| e.exec().map(String::from)));
    #[cfg(feature = "md-5")] { use md5::{Digest, Md5}; println!("{:?}", Md5::digest(black_box(p.as_bytes()))); }
    #[cfg(feature = "procfs")] println!("{:?}", procfs::process::Process::myself().and_then(|p| p.stat()).map(|s| s.rss));
}
