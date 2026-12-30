use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::io::{Cursor, Read, Seek, SeekFrom};
use zip::ZipArchive;

pub(super) const MAX_ZIP: usize = 32 * 1024 * 1024;
const MAX_EXPANDED: u64 = 32 * 1024 * 1024;
const MAX_TEXT: u64 = 1024 * 1024;
const MAX_IMAGE: u64 = 8 * 1024 * 1024;
const MAX_ENTRIES: usize = 128;
const MAX_IMAGES: usize = 32;
const MAX_DIMENSION: u32 = 8192;
const MAX_PIXELS: u64 = 32 * 1024 * 1024;
const TEXT_MEMBER: &str = "聊天记录.txt";

pub(super) struct Image {
    digest: [u8; 32],
    mime: &'static str,
    pub(super) bytes: Vec<u8>,
    pub(super) filename: String,
}

impl Image {
    pub(super) fn mime(&self) -> &'static str {
        self.mime
    }

    pub(super) fn validate(&self) -> Result<(), String> {
        let format = match self.mime {
            "image/png" => image::ImageFormat::Png,
            "image/jpeg" => image::ImageFormat::Jpeg,
            "image/gif" => image::ImageFormat::Gif,
            "image/webp" => image::ImageFormat::WebP,
            _ => return Err("分享包含不支持的图片格式。".into()),
        };
        let invalid = || "分享中的图片无法解码，请重新分享。".to_string();
        let reader = || image::ImageReader::with_format(Cursor::new(&self.bytes), format);
        let (width, height) = reader().into_dimensions().map_err(|_| invalid())?;
        if width == 0
            || height == 0
            || width > MAX_DIMENSION
            || height > MAX_DIMENSION
            || u64::from(width) * u64::from(height) > MAX_PIXELS
        {
            return Err("分享中的图片尺寸超过限制，请缩小后重新分享。".into());
        }
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(MAX_DIMENSION);
        limits.max_image_height = Some(MAX_DIMENSION);
        limits.max_alloc = Some(256 * 1024 * 1024);
        let mut decoder = reader();
        decoder.limits(limits);
        decoder.decode().map_err(|_| invalid())?;
        Ok(())
    }
}

pub(super) struct Share {
    pub(super) text: String,
    pub(super) images: Vec<Image>,
    pub(super) skipped: usize,
}

fn safe_member(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 512
        && !name.contains(['\\', ':'])
        && !name.chars().any(char::is_control)
        && name
            .trim_end_matches('/')
            .split('/')
            .all(|part| !part.is_empty() && !matches!(part, "." | ".."))
}

fn image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else {
        None
    }
}

// Bound the directory before zip allocates metadata and before it collapses duplicate names.
fn member_count(input: &mut (impl Read + Seek)) -> Option<usize> {
    let len = input.seek(SeekFrom::End(0)).ok()?;
    if !(22..=MAX_ZIP as u64).contains(&len) {
        return None;
    }
    let tail_len = len.min(22 + u16::MAX as u64);
    input.seek(SeekFrom::End(-(tail_len as i64))).ok()?;
    let mut tail = vec![0; tail_len as usize];
    input.read_exact(&mut tail).ok()?;
    for i in (0..=tail.len() - 22).rev() {
        let end = &tail[i..];
        let field = |at| u16::from_le_bytes([end[at], end[at + 1]]);
        if end.starts_with(b"PK\x05\x06") && 22 + usize::from(field(20)) == end.len() {
            let count = usize::from(field(10));
            if field(4) != 0 || field(6) != 0 || field(8) != field(10) || count > MAX_ENTRIES {
                return None;
            }
            return Some(count);
        }
    }
    None
}

pub(super) fn read_archive(mut input: impl Read + Seek) -> Result<Share, String> {
    let invalid_zip = || "微信分享压缩包无效或已损坏，请重新分享。".to_string();
    let count = member_count(&mut input).ok_or_else(invalid_zip)?;
    let mut archive = ZipArchive::new(input).map_err(|_| invalid_zip())?;
    if archive.len() != count || archive.zip64_comment().is_some() || archive.offset() != 0 {
        return Err("微信分享包含重复条目或不支持的压缩格式。".into());
    }
    let mut share = Share {
        text: String::new(),
        images: Vec::new(),
        skipped: 0,
    };
    let mut names = HashSet::new();
    let mut expanded = 0u64;
    let mut found_text = false;
    for index in 0..archive.len() {
        let mut member = archive.by_index(index).map_err(|_| invalid_zip())?;
        let name = member.name().to_owned();
        let name = name.as_str();
        if !safe_member(name)
            || member.enclosed_name().is_none()
            || member.is_symlink()
            || !names.insert(name.trim_end_matches('/').to_string())
        {
            return Err("微信分享包含不安全或重复的文件条目，未导入。".into());
        }
        if member.is_dir() {
            if member.size() != 0 {
                return Err(invalid_zip());
            }
            continue;
        }
        if member
            .unix_mode()
            .is_some_and(|mode| !matches!(mode & 0o170000, 0 | 0o100000))
        {
            return Err("微信分享包含不支持的文件条目，未导入。".into());
        }
        expanded = expanded
            .checked_add(member.size())
            .filter(|size| *size <= MAX_EXPANDED)
            .ok_or("微信分享解压后超过 32 MB，请分批分享。")?;
        let is_text = name == TEXT_MEMBER;
        if name == ".DS_Store" || name.starts_with("__MACOSX/") {
            continue;
        }
        let limit = if is_text { MAX_TEXT } else { MAX_IMAGE };
        if member.size() > limit {
            return Err(if is_text {
                "微信分享正文超过 1 MB，请分批分享。"
            } else {
                "微信分享中的单个附件超过 8 MB，请分批分享。"
            }
            .into());
        }
        let size = member.size();
        let mut bytes = Vec::new();
        (&mut member)
            .take(limit + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| invalid_zip())?;
        if bytes.len() as u64 != size {
            return Err(invalid_zip());
        }
        if is_text {
            found_text = true;
            let text = String::from_utf8(bytes).map_err(|_| "微信分享正文不是 UTF-8 文本。")?;
            share.text = text
                .trim_start_matches('\u{feff}')
                .replace("\r\n", "\n")
                .replace('\r', "\n");
        } else if let Some(mime) = image_mime(&bytes) {
            if share.images.len() >= MAX_IMAGES {
                return Err("单次分享最多 32 张图片，请分批分享。".into());
            }
            share.images.push(Image {
                digest: Sha256::digest(&bytes).into(),
                mime,
                bytes,
                filename: name
                    .rsplit('/')
                    .next()
                    .unwrap_or(name)
                    .chars()
                    .take(255)
                    .collect(),
            });
        } else {
            share.skipped += 1;
        }
    }
    if !found_text {
        return Err("没有找到聊天记录.txt。请选择微信「逐条转发」生成的压缩包。".into());
    }
    if share.text.trim().is_empty() && share.images.is_empty() {
        return Err("这批分享没有可导入的文字或图片。".into());
    }
    // A share has one source document, not one message per line or a reliable image order.
    share.images.sort_unstable_by_key(|image| image.digest);
    Ok(share)
}

impl Share {
    pub(super) fn fingerprint(&self) -> String {
        let mut digest = Sha256::new();
        digest.update(b"aimychats-wechat-share-v1\0");
        digest.update((self.text.len() as u64).to_be_bytes());
        digest.update(self.text.as_bytes());
        for image in &self.images {
            digest.update(image.digest);
        }
        hex::encode(digest.finalize())
    }
}
