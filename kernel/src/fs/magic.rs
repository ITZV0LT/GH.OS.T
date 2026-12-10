//! Content-based file identification ("what is this file really?").
//!
//! Looks at signatures and structure instead of trusting the extension. The same engine
//! identifies disk images, partition tables and filesystems, and Watchdog uses
//! [`mismatch`] to flag files whose extension lies about their content.

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Category {
    Folder,
    Text,
    Document,
    Image,
    Audio,
    Video,
    Archive,
    Executable,
    DiskImage,
    Filesystem,
    Font,
    Database,
    Encrypted,
    Data,
}

#[derive(Clone, Copy, Debug)]
pub struct FileType {
    pub name: &'static str,
    pub mime: &'static str,
    pub category: Category,
    /// Typical extensions, lowercase. First one is canonical.
    pub exts: &'static [&'static str],
}

const fn ft(name: &'static str, mime: &'static str, category: Category, exts: &'static [&'static str]) -> FileType {
    FileType { name, mime, category, exts }
}

pub const EMPTY: FileType = ft("Empty file", "application/x-empty", Category::Data, &[]);
pub const UNKNOWN: FileType = ft("Binary data", "application/octet-stream", Category::Data, &["bin"]);
pub const TEXT: FileType = ft("Plain text", "text/plain", Category::Text, &["txt", "log", "md", "cfg", "conf", "ini", "rs", "c", "h", "py", "toml", "csv"]);

fn at(d: &[u8], off: usize, sig: &[u8]) -> bool {
    d.len() >= off + sig.len() && &d[off..off + sig.len()] == sig
}

/// Identify data by content. Only the first ~64 KiB are needed.
pub fn identify(d: &[u8]) -> FileType {
    use Category::*;
    if d.is_empty() {
        return EMPTY;
    }
    let sigs: &[(usize, &[u8], FileType)] = &[
        (0, b"\x89PNG\r\n\x1a\n", ft("PNG image", "image/png", Image, &["png"])),
        (0, b"\xFF\xD8\xFF", ft("JPEG image", "image/jpeg", Image, &["jpg", "jpeg", "jfif"])),
        (0, b"GIF87a", ft("GIF image", "image/gif", Image, &["gif"])),
        (0, b"GIF89a", ft("GIF image", "image/gif", Image, &["gif"])),
        (0, b"BM", ft("BMP image", "image/bmp", Image, &["bmp", "dib"])),
        (0, b"II*\0", ft("TIFF image", "image/tiff", Image, &["tif", "tiff"])),
        (0, b"MM\0*", ft("TIFF image", "image/tiff", Image, &["tif", "tiff"])),
        (0, b"\0\0\x01\0", ft("Windows icon", "image/x-icon", Image, &["ico"])),
        (0, b"8BPS", ft("Photoshop image", "image/vnd.adobe.photoshop", Image, &["psd"])),
        (0, b"qoif", ft("QOI image", "image/qoi", Image, &["qoi"])),
        (0, b"%PDF-", ft("PDF document", "application/pdf", Document, &["pdf"])),
        (0, b"{\\rtf", ft("Rich Text document", "application/rtf", Document, &["rtf"])),
        (0, b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1", ft("OLE2 compound file (legacy Office/MSI)", "application/x-ole-storage", Document, &["doc", "xls", "ppt", "msi"])),
        (0, b"7z\xBC\xAF\x27\x1C", ft("7-Zip archive", "application/x-7z-compressed", Archive, &["7z"])),
        (0, b"Rar!\x1A\x07\x01\x00", ft("RAR 5 archive", "application/vnd.rar", Archive, &["rar"])),
        (0, b"Rar!\x1A\x07\x00", ft("RAR archive", "application/vnd.rar", Archive, &["rar"])),
        (0, b"\x1F\x8B", ft("gzip compressed", "application/gzip", Archive, &["gz", "tgz"])),
        (0, b"BZh", ft("bzip2 compressed", "application/x-bzip2", Archive, &["bz2", "tbz2"])),
        (0, b"\xFD7zXZ\0", ft("XZ compressed", "application/x-xz", Archive, &["xz", "txz"])),
        (0, b"\x28\xB5\x2F\xFD", ft("Zstandard compressed", "application/zstd", Archive, &["zst"])),
        (0, b"\x04\x22\x4D\x18", ft("LZ4 compressed", "application/x-lz4", Archive, &["lz4"])),
        (0, b"\x5D\0\0", ft("LZMA compressed", "application/x-lzma", Archive, &["lzma"])),
        (0, b"LZIP", ft("lzip compressed", "application/x-lzip", Archive, &["lz"])),
        (0, b"MSCF", ft("Microsoft Cabinet", "application/vnd.ms-cab-compressed", Archive, &["cab"])),
        (0, b"!<arch>\n", ft("ar archive (deb/static lib)", "application/x-archive", Archive, &["a", "deb", "ar"])),
        (0, b"\xED\xAB\xEE\xDB", ft("RPM package", "application/x-rpm", Archive, &["rpm"])),
        (0, b"070707", ft("cpio archive", "application/x-cpio", Archive, &["cpio"])),
        (0, b"070701", ft("cpio archive", "application/x-cpio", Archive, &["cpio"])),
        (0, b"xar!", ft("XAR archive (pkg)", "application/x-xar", Archive, &["xar", "pkg"])),
        (0, b"\x60\xEA", ft("ARJ archive", "application/x-arj", Archive, &["arj"])),
        (2, b"-lh", ft("LHA archive", "application/x-lzh-compressed", Archive, &["lzh", "lha"])),
        (0, b"\x1F\x9D", ft("Unix compress (.Z)", "application/x-compress", Archive, &["z"])),
        (0, b"hsqs", ft("SquashFS image", "application/x-squashfs", DiskImage, &["squashfs", "snap"])),
        (0, b"\x7FELF", ft("ELF executable", "application/x-elf", Executable, &["elf", "so", "o"])),
        (0, b"\xCF\xFA\xED\xFE", ft("Mach-O executable", "application/x-mach-binary", Executable, &["dylib", "macho"])),
        (0, b"\xCE\xFA\xED\xFE", ft("Mach-O executable (32-bit)", "application/x-mach-binary", Executable, &["dylib"])),
        (0, b"\0asm", ft("WebAssembly module", "application/wasm", Executable, &["wasm"])),
        (0, b"dex\n", ft("Android DEX", "application/x-dex", Executable, &["dex"])),
        (0, b"#!", ft("Script", "text/x-script", Executable, &["sh", "py", "pl", "rb"])),
        (0, b"ID3", ft("MP3 audio", "audio/mpeg", Audio, &["mp3"])),
        (0, b"fLaC", ft("FLAC audio", "audio/flac", Audio, &["flac"])),
        (0, b"OggS", ft("Ogg media", "audio/ogg", Audio, &["ogg", "oga", "opus", "ogv"])),
        (0, b"MThd", ft("MIDI audio", "audio/midi", Audio, &["mid", "midi"])),
        (0, b"\x1A\x45\xDF\xA3", ft("Matroska/WebM video", "video/x-matroska", Video, &["mkv", "webm", "mka"])),
        (0, b"FLV", ft("Flash video", "video/x-flv", Video, &["flv"])),
        (0, b"SQLite format 3\0", ft("SQLite database", "application/vnd.sqlite3", Database, &["sqlite", "db", "sqlite3"])),
        (0, b"\0\x01\0\0", ft("TrueType font", "font/ttf", Font, &["ttf"])),
        (0, b"OTTO", ft("OpenType font", "font/otf", Font, &["otf"])),
        (0, b"wOFF", ft("WOFF font", "font/woff", Font, &["woff"])),
        (0, b"wOF2", ft("WOFF2 font", "font/woff2", Font, &["woff2"])),
        (0, b"LUKS\xBA\xBE", ft("LUKS encrypted volume", "application/x-luks", Encrypted, &["luks", "img"])),
        (3, b"-FVE-FS-", ft("BitLocker encrypted volume", "application/x-bitlocker", Encrypted, &["img", "bek"])),
        (0, b"-----BEGIN PGP MESSAGE", ft("PGP encrypted message", "application/pgp-encrypted", Encrypted, &["pgp", "asc", "gpg"])),
        (0, b"QFI\xFB", ft("QEMU QCOW2 disk image", "application/x-qemu-disk", DiskImage, &["qcow2"])),
        (0, b"vhdxfile", ft("Hyper-V VHDX disk image", "application/x-vhdx", DiskImage, &["vhdx"])),
        (0, b"conectix", ft("VHD disk image", "application/x-vhd", DiskImage, &["vhd"])),
        (0, b"KDMV", ft("VMware VMDK disk image", "application/x-vmdk", DiskImage, &["vmdk"])),
        (0, b"<<< Oracle VM VirtualBox Disk Image", ft("VirtualBox VDI disk image", "application/x-vdi", DiskImage, &["vdi"])),
        (0x8001, b"CD001", ft("ISO 9660 disc image", "application/x-iso9660-image", DiskImage, &["iso"])),
        (0x9001, b"CD001", ft("ISO 9660 disc image", "application/x-iso9660-image", DiskImage, &["iso"])),
        (257, b"ustar", ft("tar archive", "application/x-tar", Archive, &["tar"])),
        (512, b"EFI PART", ft("Disk image (GPT partitioned)", "application/x-raw-disk-image", DiskImage, &["img", "raw", "bin"])),
        (3, b"NTFS    ", ft("NTFS volume", "application/x-ntfs", Filesystem, &["img"])),
        (3, b"EXFAT   ", ft("exFAT volume", "application/x-exfat", Filesystem, &["img"])),
        (82, b"FAT32   ", ft("FAT32 volume", "application/x-fat", Filesystem, &["img"])),
        (54, b"FAT16   ", ft("FAT16 volume", "application/x-fat", Filesystem, &["img"])),
        (54, b"FAT12   ", ft("FAT12 volume", "application/x-fat", Filesystem, &["img", "ima"])),
        (1080, b"\x53\xEF", ft("ext2/3/4 volume", "application/x-ext4", Filesystem, &["img", "ext4"])),
        (0x10040, b"_BHRfS_M", ft("Btrfs volume", "application/x-btrfs", Filesystem, &["img"])),
        (0, b"XFSB", ft("XFS volume", "application/x-xfs", Filesystem, &["img"])),
        (32, b"NXSB", ft("APFS container", "application/x-apfs", Filesystem, &["img"])),
        (1024, b"H+", ft("HFS+ volume", "application/x-hfsplus", Filesystem, &["img", "dmg"])),
        (1024, b"HX", ft("HFSX volume", "application/x-hfsplus", Filesystem, &["img", "dmg"])),
        (3, b"ReFS", ft("ReFS volume", "application/x-refs", Filesystem, &["img"])),
    ];
    for (off, sig, t) in sigs {
        if at(d, *off, sig) {
            return refine(d, *t);
        }
    }
    // Container formats that need a second look.
    if at(d, 0, b"PK\x03\x04") || at(d, 0, b"PK\x05\x06") {
        return zip_flavor(d);
    }
    if at(d, 0, b"RIFF") && d.len() >= 12 {
        return match &d[8..12] {
            b"WAVE" => ft("WAV audio", "audio/wav", Audio, &["wav"]),
            b"AVI " => ft("AVI video", "video/x-msvideo", Video, &["avi"]),
            b"WEBP" => ft("WebP image", "image/webp", Image, &["webp"]),
            _ => ft("RIFF container", "application/x-riff", Data, &["riff"]),
        };
    }
    if at(d, 4, b"ftyp") && d.len() >= 12 {
        return match &d[8..12] {
            b"heic" | b"heix" | b"mif1" => ft("HEIF image", "image/heif", Image, &["heic", "heif"]),
            b"avif" => ft("AVIF image", "image/avif", Image, &["avif"]),
            b"qt  " => ft("QuickTime video", "video/quicktime", Video, &["mov"]),
            b"M4A " => ft("MPEG-4 audio", "audio/mp4", Audio, &["m4a"]),
            _ => ft("MPEG-4 video", "video/mp4", Video, &["mp4", "m4v"]),
        };
    }
    if at(d, 0, b"\xCA\xFE\xBA\xBE") {
        // Java class files and Mach-O fat binaries share this magic; disambiguate by version.
        if d.len() >= 8 && u16::from_be_bytes([d[6], d[7]]) >= 45 {
            return ft("Java class file", "application/java-vm", Executable, &["class"]);
        }
        return ft("Mach-O universal binary", "application/x-mach-binary", Executable, &["app", "dylib"]);
    }
    if at(d, 0, b"MZ") {
        return pe_flavor(d);
    }
    if d.len() >= 2 && d[0] == 0xFF && d[1] & 0xE0 == 0xE0 {
        return ft("MP3 audio", "audio/mpeg", Audio, &["mp3"]);
    }
    if at(d, 510, b"\x55\xAA") && d.len() >= 512 {
        return ft("Disk image (MBR partitioned)", "application/x-raw-disk-image", DiskImage, &["img", "raw"]);
    }
    text_flavor(d)
}

fn refine(d: &[u8], t: FileType) -> FileType {
    // A shebang tells us the interpreter.
    if t.name == "Script" {
        let line = d.split(|&b| b == b'\n').next().unwrap_or(&[]);
        let line = core::str::from_utf8(line).unwrap_or("");
        if line.contains("python") {
            return ft("Python script", "text/x-python", Category::Executable, &["py"]);
        }
        if line.contains("sh") {
            return ft("Shell script", "text/x-shellscript", Category::Executable, &["sh"]);
        }
    }
    t
}

fn contains(d: &[u8], needle: &[u8]) -> bool {
    d.windows(needle.len()).any(|w| w == needle)
}

fn zip_flavor(d: &[u8]) -> FileType {
    use Category::*;
    let head = &d[..d.len().min(65536)];
    if contains(head, b"word/") {
        return ft("Word document (DOCX)", "application/vnd.openxmlformats-officedocument.wordprocessingml.document", Document, &["docx"]);
    }
    if contains(head, b"xl/") {
        return ft("Excel workbook (XLSX)", "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet", Document, &["xlsx"]);
    }
    if contains(head, b"ppt/") {
        return ft("PowerPoint deck (PPTX)", "application/vnd.openxmlformats-officedocument.presentationml.presentation", Document, &["pptx"]);
    }
    if contains(head, b"mimetypeapplication/vnd.oasis.opendocument") {
        return ft("OpenDocument file", "application/vnd.oasis.opendocument", Document, &["odt", "ods", "odp"]);
    }
    if contains(head, b"mimetypeapplication/epub+zip") {
        return ft("EPUB e-book", "application/epub+zip", Document, &["epub"]);
    }
    if contains(head, b"AndroidManifest.xml") {
        return ft("Android package (APK)", "application/vnd.android.package-archive", Executable, &["apk"]);
    }
    if contains(head, b"META-INF/MANIFEST.MF") {
        return ft("Java archive (JAR)", "application/java-archive", Executable, &["jar"]);
    }
    ft("ZIP archive", "application/zip", Archive, &["zip"])
}

fn pe_flavor(d: &[u8]) -> FileType {
    use Category::*;
    if d.len() >= 0x40 {
        let off = u32::from_le_bytes([d[0x3C], d[0x3D], d[0x3E], d[0x3F]]) as usize;
        if at(d, off, b"PE\0\0") && d.len() >= off + 24 {
            let chars = u16::from_le_bytes([d[off + 22], d[off + 23]]);
            if chars & 0x2000 != 0 {
                return ft("Windows DLL", "application/x-msdownload", Executable, &["dll", "sys", "ocx"]);
            }
            let sub_off = off + 24 + 68;
            if d.len() > sub_off + 1 && u16::from_le_bytes([d[sub_off], d[sub_off + 1]]) == 10 {
                return ft("UEFI application", "application/efi", Executable, &["efi"]);
            }
            return ft("Windows executable (PE)", "application/vnd.microsoft.portable-executable", Executable, &["exe", "scr", "com"]);
        }
    }
    ft("DOS executable", "application/x-dosexec", Executable, &["exe", "com"])
}

fn text_flavor(d: &[u8]) -> FileType {
    use Category::*;
    let head = &d[..d.len().min(8192)];
    let body = head.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(head);
    let printable = body.iter().filter(|&&b| b == b'\n' || b == b'\r' || b == b'\t' || b >= 0x20).count();
    if body.contains(&0) || printable * 100 < body.len() * 95 {
        return UNKNOWN;
    }
    let t = core::str::from_utf8(body).unwrap_or("");
    let trimmed = t.trim_start();
    let lower_start: alloc::string::String = trimmed.chars().take(64).collect::<alloc::string::String>().to_ascii_lowercase();
    if lower_start.starts_with("<!doctype html") || lower_start.starts_with("<html") {
        return ft("HTML document", "text/html", Document, &["html", "htm"]);
    }
    if lower_start.starts_with("<svg") || (lower_start.starts_with("<?xml") && t.contains("<svg")) {
        return ft("SVG image", "image/svg+xml", Image, &["svg"]);
    }
    if lower_start.starts_with("<?xml") {
        return ft("XML document", "application/xml", Text, &["xml"]);
    }
    if (trimmed.starts_with('{') || trimmed.starts_with('[')) && (t.contains("\":") || t.trim_end().ends_with(']')) {
        return ft("JSON data", "application/json", Text, &["json"]);
    }
    if trimmed.starts_with("-----BEGIN ") {
        return ft("PEM certificate/key", "application/x-pem-file", Text, &["pem", "crt", "key"]);
    }
    TEXT
}

/// Identify a file by content and by name together.
pub fn identify_named(name: &str, d: &[u8]) -> FileType {
    let t = identify(d);
    // a .dmg's marker is at its end (its start is usually compressed): trust the name when the
    // start says nothing else
    if t.category == Category::Data && super::extension(name).as_deref() == Some("dmg") {
        return ft("Apple disk image", "application/x-apple-diskimage", Category::DiskImage, &["dmg"]);
    }
    // Plain text: let the extension pick a nicer label without changing the category.
    if t.category == Category::Text && t.name == "Plain text" {
        if let Some(ext) = super::extension(name) {
            let label = match ext.as_str() {
                "md" => "Markdown text",
                "rs" => "Rust source",
                "c" | "h" => "C source",
                "py" => "Python script",
                "toml" | "ini" | "cfg" | "conf" => "Configuration file",
                "csv" => "CSV table",
                "log" => "Log file",
                _ => return t,
            };
            return FileType { name: label, ..t };
        }
    }
    t
}

/// Returns a warning if the extension claims a different kind of file than the content.
/// Executables disguised as documents/images are the classic malware trick.
pub fn mismatch(name: &str, t: &FileType) -> Option<alloc::string::String> {
    let ext = super::extension(name)?;
    if t.exts.is_empty() || t.exts.contains(&ext.as_str()) || t.category == Category::Text {
        return None;
    }
    let claimed = claimed_category(&ext)?;
    if claimed == t.category {
        return None;
    }
    Some(alloc::format!(".{ext} file is actually: {}", t.name))
}

fn claimed_category(ext: &str) -> Option<Category> {
    use Category::*;
    Some(match ext {
        "txt" | "md" | "log" | "csv" | "json" | "xml" => Text,
        "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "odt" | "rtf" | "epub" => Document,
        "png" | "jpg" | "jpeg" | "gif" | "bmp" | "webp" | "tif" | "tiff" | "ico" | "heic" | "svg" => Image,
        "mp3" | "flac" | "wav" | "ogg" | "m4a" | "aac" => Audio,
        "mp4" | "mkv" | "avi" | "mov" | "webm" => Video,
        "zip" | "7z" | "rar" | "tar" | "gz" | "xz" | "bz2" | "zst" | "cab" => Archive,
        "exe" | "dll" | "elf" | "so" | "efi" | "msi" | "scr" | "com" => Executable,
        "iso" | "img" | "vhd" | "vhdx" | "vmdk" | "qcow2" => DiskImage,
        "ttf" | "otf" | "woff" | "woff2" => Font,
        _ => return None,
    })
}
