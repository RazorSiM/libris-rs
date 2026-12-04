use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use md5::{Digest as _, Md5};
use quick_xml::Reader;
use quick_xml::Writer;
use quick_xml::events::{BytesEnd, BytesStart, BytesText, Event};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use zip::write::SimpleFileOptions;
use zip::{ZipArchive, ZipWriter};

use crate::domain::languages::{detect_language, normalize_language};
use crate::domain::ssrf::detect_image_extension;
use crate::error::{AppError, AppResult};

const MAX_ZIP_ENTRIES: usize = 10_000;
const MAX_XML_BYTES: usize = 2 * 1024 * 1024;
const MAX_COVER_BYTES: usize = 20 * 1024 * 1024;
const MAX_EMBED_TOTAL_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NormalizedMetadata {
    pub title: Option<String>,
    pub author: Option<String>,
    pub isbn_10: Option<String>,
    pub isbn_13: Option<String>,
    pub publisher: Option<String>,
    pub published_year: Option<i32>,
    pub language: Option<String>,
    pub description: Option<String>,
    pub cover_url: Option<String>,
    pub page_count: Option<i32>,
    pub series: Option<String>,
    pub series_index: Option<f32>,
    #[serde(default)]
    pub genres: Vec<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    pub hardcover_book_id: Option<i32>,
    pub hardcover_edition_id: Option<i32>,
}

#[derive(Debug, Clone)]
pub struct ParsedEpub {
    pub metadata: NormalizedMetadata,
    pub cover_bytes: Option<Vec<u8>>,
    pub cover_ext: Option<String>,
}

fn read_limited_bytes<R: Read>(reader: R, max_bytes: usize) -> AppResult<Vec<u8>> {
    let mut buf = Vec::new();
    reader.take((max_bytes as u64) + 1).read_to_end(&mut buf)?;
    if buf.len() > max_bytes {
        return Err(AppError::msg(format!("EPUB entry exceeds {max_bytes} byte limit")));
    }
    Ok(buf)
}

fn read_limited_string<R: Read>(reader: R, max_bytes: usize) -> AppResult<String> {
    let bytes = read_limited_bytes(reader, max_bytes)?;
    String::from_utf8(bytes).map_err(|e| AppError::msg(format!("Invalid UTF-8 in XML: {e}")))
}

pub fn compute_sha256(path: &Path) -> AppResult<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65_536];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

pub fn compute_partial_md5(path: &Path) -> AppResult<String> {
    const SAMPLE_SIZE: usize = 1024;
    let mut file = File::open(path)?;
    let mut hasher = Md5::new();
    let mut buf = [0u8; SAMPLE_SIZE];

    for i in -1_i32..=10 {
        let shift = ((2 * i) % 32 + 32) % 32;
        let offset = ((SAMPLE_SIZE as u64) << shift) & 0xFFFF_FFFF;
        // For i == -1, offset = (1024 << 30) & 0xFFFFFFFF == 0
        file.seek(SeekFrom::Start(offset))?;
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }

    Ok(hex::encode(hasher.finalize()))
}

pub fn is_valid_epub(path: &Path) -> bool {
    let Ok(file) = File::open(path) else {
        return false;
    };
    let Ok(mut archive) = ZipArchive::new(file) else {
        return false;
    };
    if archive.len() > MAX_ZIP_ENTRIES {
        return false;
    }
    archive.by_name("META-INF/container.xml").is_ok()
}

fn find_opf_path<R: Read + Seek>(archive: &mut ZipArchive<R>) -> AppResult<String> {
    let container = archive
        .by_name("META-INF/container.xml")
        .map_err(|_| AppError::msg("Missing META-INF/container.xml"))?;
    let xml = read_limited_string(container, MAX_XML_BYTES)?;

    let mut reader = Reader::from_str(&xml);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Empty(e)) | Ok(Event::Start(e)) if e.local_name().as_ref() == "rootfile" => {
                for attr in e.attributes().flatten() {
                    if attr.key.local_name().as_ref() == "full-path"
                        && let Ok(val) = attr.normalized_value(quick_xml::XmlVersion::Implicit1_0)
                    {
                        return Ok(val.into_owned());
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(AppError::msg(format!("container.xml parse error: {e}"))),
            _ => {}
        }
        buf.clear();
    }

    Err(AppError::msg("No rootfile found in container.xml"))
}

fn extract_year(raw: &str) -> Option<i32> {
    let digits: String = raw.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.len() >= 4 {
        let year: i32 = digits[..4].parse().ok()?;
        if (1000..=2100).contains(&year) {
            return Some(year);
        }
    }
    None
}

fn clean_isbn(raw: &str) -> Option<String> {
    let mut s = raw.trim();
    if s.len() >= 9 && s[..9].eq_ignore_ascii_case("urn:isbn:") {
        s = s[9..].trim();
    } else if s.len() >= 5 && s[..5].eq_ignore_ascii_case("isbn:") {
        s = s[5..].trim();
    }
    let cleaned: String = s
        .chars()
        .filter(|c| *c != '-' && !c.is_whitespace())
        .collect::<String>()
        .to_ascii_uppercase();
    if cleaned.len() == 13 && cleaned.bytes().all(|b| b.is_ascii_digit()) {
        return Some(cleaned);
    }
    if cleaned.len() == 10 {
        let bytes = cleaned.as_bytes();
        if bytes[..9].iter().all(u8::is_ascii_digit) && (bytes[9].is_ascii_digit() || bytes[9] == b'X') {
            return Some(cleaned);
        }
    }
    None
}

fn resolve_xml_entity(raw: &str) -> Option<String> {
    match raw {
        "amp" => Some("&".to_owned()),
        "lt" => Some("<".to_owned()),
        "gt" => Some(">".to_owned()),
        "quot" => Some("\"".to_owned()),
        "apos" => Some("'".to_owned()),
        s if s.starts_with("#x") || s.starts_with("#X") => u32::from_str_radix(&s[2..], 16)
            .ok()
            .and_then(char::from_u32)
            .map(|c| c.to_string()),
        s if s.starts_with('#') => s[1..]
            .parse::<u32>()
            .ok()
            .and_then(char::from_u32)
            .map(|c| c.to_string()),
        _ => None,
    }
}

fn percent_decode_path(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = ((bytes[i + 1] as char).to_digit(16), (bytes[i + 2] as char).to_digit(16))
        {
            out.push(((hi << 4) | lo) as u8);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn resolve_zip_href(opf_dir: &str, href: &str) -> Option<String> {
    let decoded = percent_decode_path(href);
    let combined = if opf_dir.is_empty() {
        decoded
    } else {
        format!("{opf_dir}/{decoded}")
    };
    let mut parts: Vec<&str> = Vec::new();
    for seg in combined.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            s => parts.push(s),
        }
    }
    if parts.is_empty() { None } else { Some(parts.join("/")) }
}

pub fn parse_epub(path: &Path) -> AppResult<ParsedEpub> {
    let file = File::open(path)?;
    let mut archive = ZipArchive::new(file).map_err(|e| AppError::msg(format!("Invalid EPUB ZIP: {e}")))?;
    if archive.len() > MAX_ZIP_ENTRIES {
        return Err(AppError::msg("EPUB contains too many ZIP entries"));
    }

    let opf_path = find_opf_path(&mut archive)?;
    let opf_dir = Path::new(&opf_path)
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();

    let opf_xml = {
        let opf_file = archive
            .by_name(&opf_path)
            .map_err(|_| AppError::msg(format!("Missing OPF at {opf_path}")))?;
        read_limited_string(opf_file, MAX_XML_BYTES)?
    };

    let mut meta = NormalizedMetadata::default();
    let mut manifest: HashMap<String, (String, String)> = HashMap::new();
    let mut cover_id: Option<String> = None;
    let mut cover_href_from_props: Option<String> = None;

    let mut reader = Reader::from_str(&opf_xml);
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();
    let mut current_tag: Option<String> = None;
    let mut current_meta_name: Option<String> = None;
    let mut text_buf = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let local = e.local_name().as_ref().to_owned();
                text_buf.clear();
                if local == "item" {
                    let mut id = None;
                    let mut href = None;
                    let mut media_type = None;
                    let mut properties = None;
                    for attr in e.attributes().flatten() {
                        let k = attr.key.local_name().as_ref().to_owned();
                        let Ok(v) = attr.normalized_value(quick_xml::XmlVersion::Implicit1_0) else {
                            continue;
                        };
                        let v = v.into_owned();
                        match k.as_str() {
                            "id" => id = Some(v),
                            "href" => href = Some(v),
                            "media-type" => media_type = Some(v),
                            "properties" => properties = Some(v),
                            _ => {}
                        }
                    }
                    if let (Some(id), Some(href)) = (id, href) {
                        if properties
                            .as_deref()
                            .is_some_and(|p| p.split_whitespace().any(|tok| tok == "cover-image"))
                        {
                            cover_href_from_props = Some(href.clone());
                        }
                        manifest.insert(id, (href, media_type.unwrap_or_default()));
                    }
                } else if local == "meta" {
                    let mut name_attr = None;
                    let mut content_attr = None;
                    let mut prop_attr = None;
                    for attr in e.attributes().flatten() {
                        let k = attr.key.local_name().as_ref().to_owned();
                        let Ok(v) = attr.normalized_value(quick_xml::XmlVersion::Implicit1_0) else {
                            continue;
                        };
                        let v = v.into_owned();
                        match k.as_str() {
                            "name" => name_attr = Some(v),
                            "content" => content_attr = Some(v),
                            "property" => prop_attr = Some(v),
                            _ => {}
                        }
                    }
                    if name_attr.as_deref() == Some("cover") {
                        cover_id = content_attr;
                    } else if name_attr.as_deref() == Some("calibre:series") {
                        meta.series = content_attr.filter(|s| !s.trim().is_empty());
                    } else if name_attr.as_deref() == Some("calibre:series_index") {
                        meta.series_index = content_attr.and_then(|s| s.parse::<f32>().ok());
                    }
                    current_meta_name = prop_attr;
                }
                current_tag = Some(local);
            }
            Ok(Event::Empty(e)) => {
                let local = e.local_name().as_ref().to_owned();
                if local == "item" {
                    let mut id = None;
                    let mut href = None;
                    let mut media_type = None;
                    let mut properties = None;
                    for attr in e.attributes().flatten() {
                        let k = attr.key.local_name().as_ref().to_owned();
                        let Ok(v) = attr.normalized_value(quick_xml::XmlVersion::Implicit1_0) else {
                            continue;
                        };
                        let v = v.into_owned();
                        match k.as_str() {
                            "id" => id = Some(v),
                            "href" => href = Some(v),
                            "media-type" => media_type = Some(v),
                            "properties" => properties = Some(v),
                            _ => {}
                        }
                    }
                    if let (Some(id), Some(href)) = (id, href) {
                        if properties
                            .as_deref()
                            .is_some_and(|p| p.split_whitespace().any(|tok| tok == "cover-image"))
                        {
                            cover_href_from_props = Some(href.clone());
                        }
                        manifest.insert(id, (href, media_type.unwrap_or_default()));
                    }
                } else if local == "meta" {
                    let mut name_attr = None;
                    let mut content_attr = None;
                    for attr in e.attributes().flatten() {
                        let k = attr.key.local_name().as_ref().to_owned();
                        let Ok(v) = attr.normalized_value(quick_xml::XmlVersion::Implicit1_0) else {
                            continue;
                        };
                        let v = v.into_owned();
                        match k.as_str() {
                            "name" => name_attr = Some(v),
                            "content" => content_attr = Some(v),
                            _ => {}
                        }
                    }
                    if name_attr.as_deref() == Some("cover") {
                        cover_id = content_attr;
                    } else if name_attr.as_deref() == Some("calibre:series") {
                        meta.series = content_attr.filter(|s| !s.trim().is_empty());
                    } else if name_attr.as_deref() == Some("calibre:series_index") {
                        meta.series_index = content_attr.and_then(|s| s.parse::<f32>().ok());
                    }
                }
            }
            Ok(Event::Text(e)) => {
                if current_tag.is_some() {
                    text_buf.push_str(e.as_ref());
                }
            }
            Ok(Event::CData(e)) => {
                if current_tag.is_some() {
                    text_buf.push_str(e.as_ref());
                }
            }
            Ok(Event::GeneralRef(e)) => {
                if current_tag.is_some()
                    && let Some(resolved) = resolve_xml_entity(e.as_ref())
                {
                    text_buf.push_str(&resolved);
                }
            }
            Ok(Event::End(_)) => {
                let text = text_buf.trim().to_owned();
                if !text.is_empty() {
                    match current_tag.as_deref() {
                        Some("title") if meta.title.is_none() => meta.title = Some(text),
                        Some("creator") if meta.author.is_none() => meta.author = Some(text),
                        Some("publisher") if meta.publisher.is_none() => meta.publisher = Some(text),
                        Some("description") if meta.description.is_none() => {
                            meta.description = Some(text);
                        }
                        Some("language") if meta.language.is_none() => {
                            meta.language = normalize_language(Some(&text));
                        }
                        Some("date") if meta.published_year.is_none() => {
                            meta.published_year = extract_year(&text);
                        }
                        Some("subject") => {
                            if !meta.genres.iter().any(|g| g.eq_ignore_ascii_case(&text)) {
                                meta.genres.push(text);
                            }
                        }
                        Some("identifier") => {
                            if let Some(isbn) = clean_isbn(&text) {
                                if isbn.len() == 13 && meta.isbn_13.is_none() {
                                    meta.isbn_13 = Some(isbn);
                                } else if isbn.len() == 10 && meta.isbn_10.is_none() {
                                    meta.isbn_10 = Some(isbn);
                                }
                            }
                        }
                        Some("meta")
                            if current_meta_name.as_deref() == Some("belongs-to-collection")
                                && meta.series.is_none() =>
                        {
                            meta.series = Some(text);
                        }
                        _ => {}
                    }
                }
                text_buf.clear();
                current_tag = None;
                current_meta_name = None;
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(AppError::msg(format!("OPF parse error: {e}"))),
            _ => {}
        }
        buf.clear();
    }

    if meta.language.is_none() {
        let sample = format!(
            "{} {}",
            meta.title.as_deref().unwrap_or(""),
            meta.description.as_deref().unwrap_or("")
        );
        meta.language = detect_language(&sample);
    }

    let cover_href =
        cover_href_from_props.or_else(|| cover_id.and_then(|id| manifest.get(&id).map(|(h, _)| h.clone())));

    let mut cover_bytes = None;
    let mut cover_ext = None;
    if let Some(href) = cover_href
        && let Some(zip_entry_path) = resolve_zip_href(&opf_dir, &href)
        && let Ok(entry) = archive.by_name(&zip_entry_path)
        && let Ok(bytes) = read_limited_bytes(entry, MAX_COVER_BYTES)
        && let Some(ext) = detect_image_extension(&bytes)
    {
        cover_bytes = Some(bytes);
        cover_ext = Some(ext.to_owned());
    }

    Ok(ParsedEpub {
        metadata: meta,
        cover_bytes,
        cover_ext,
    })
}

struct TempFileGuard(Option<PathBuf>);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

pub fn embed_metadata(epub_path: &Path, meta: &NormalizedMetadata) -> AppResult<()> {
    let src = File::open(epub_path)?;
    let mut archive = ZipArchive::new(src)?;
    if archive.len() > MAX_ZIP_ENTRIES {
        return Err(AppError::msg("EPUB contains too many ZIP entries"));
    }
    let opf_path = find_opf_path(&mut archive)?;

    let opf_xml = {
        let opf = archive.by_name(&opf_path)?;
        read_limited_string(opf, MAX_XML_BYTES)?
    };

    let updated_opf = rewrite_opf_metadata(&opf_xml, meta)?;

    let tmp_path = epub_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(format!(".embed-{}.tmp", uuid::Uuid::new_v4()));
    let mut guard = TempFileGuard(Some(tmp_path.clone()));
    {
        let out_file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        let mut writer = ZipWriter::new(out_file);
        let stored = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        let deflated = SimpleFileOptions::default();
        let mut total_copied: u64 = 0;

        for i in 0..archive.len() {
            let entry = archive.by_index(i)?;
            let name = entry.name()?.into_owned();
            if entry.is_dir() {
                writer.add_directory(&name, stored)?;
                continue;
            }
            if name == opf_path {
                writer.start_file(&name, deflated)?;
                writer.write_all(updated_opf.as_bytes())?;
                total_copied = total_copied.saturating_add(updated_opf.len() as u64);
            } else {
                let opts = if name == "mimetype" { stored } else { deflated };
                writer.start_file(&name, opts)?;
                let remaining = MAX_EMBED_TOTAL_BYTES.saturating_sub(total_copied);
                let mut limited = entry.take(remaining + 1);
                let copied = std::io::copy(&mut limited, &mut writer)?;
                total_copied = total_copied.saturating_add(copied);
                if total_copied > MAX_EMBED_TOTAL_BYTES {
                    return Err(AppError::msg("EPUB uncompressed size exceeds safety limit"));
                }
            }
        }
        writer.finish()?;
    }

    std::fs::rename(&tmp_path, epub_path)?;
    guard.0 = None;
    Ok(())
}

fn should_strip_dc_field(local: &str, meta: &NormalizedMetadata) -> bool {
    match local {
        "title" => meta.title.is_some(),
        "creator" => meta.author.is_some(),
        "publisher" => meta.publisher.is_some(),
        "language" => meta.language.is_some(),
        "description" => meta.description.is_some(),
        "subject" => !meta.genres.is_empty(),
        _ => false,
    }
}

fn has_dc_ns(e: &BytesStart<'_>) -> bool {
    e.attributes().flatten().any(|attr| {
        let key = attr.key.as_ref();
        key == "xmlns:dc"
            && attr
                .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                .is_ok_and(|v| v.as_ref() == "http://purl.org/dc/elements/1.1/")
    })
}

fn rewrite_opf_metadata(opf_xml: &str, meta: &NormalizedMetadata) -> AppResult<String> {
    let mut reader = Reader::from_str(opf_xml);
    let mut writer = Writer::new(Vec::new());
    let mut buf = Vec::new();
    let mut in_metadata = false;
    let mut skip_depth = 0usize;
    let mut package_has_dc = false;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                if skip_depth > 0 {
                    skip_depth += 1;
                    buf.clear();
                    continue;
                }
                let local = e.local_name().as_ref().to_owned();
                if local == "package" && has_dc_ns(&e) {
                    package_has_dc = true;
                }
                if in_metadata && should_strip_dc_field(&local, meta) {
                    skip_depth = 1;
                    buf.clear();
                    continue;
                }
                if local == "metadata" {
                    in_metadata = true;
                    if !package_has_dc && !has_dc_ns(&e) {
                        let mut elem = e.into_owned();
                        elem.push_attribute(("xmlns:dc", "http://purl.org/dc/elements/1.1/"));
                        writer.write_event(Event::Start(elem))?;
                        buf.clear();
                        continue;
                    }
                }
                writer.write_event(Event::Start(e))?;
            }
            Ok(Event::Empty(e)) => {
                if skip_depth > 0 {
                    buf.clear();
                    continue;
                }
                let local = e.local_name().as_ref().to_owned();
                if in_metadata && should_strip_dc_field(&local, meta) {
                    buf.clear();
                    continue;
                }
                writer.write_event(Event::Empty(e))?;
            }
            Ok(Event::End(e)) => {
                if skip_depth > 0 {
                    skip_depth -= 1;
                    buf.clear();
                    continue;
                }
                let local = e.local_name().as_ref().to_owned();
                if local == "metadata" && in_metadata {
                    write_dc_fields(&mut writer, meta)?;
                    in_metadata = false;
                }
                writer.write_event(Event::End(e))?;
            }
            Ok(Event::Eof) => break,
            Ok(ev) => {
                if skip_depth == 0 {
                    writer.write_event(ev)?;
                }
            }
            Err(e) => return Err(AppError::msg(format!("OPF rewrite error: {e}"))),
        }
        buf.clear();
    }

    String::from_utf8(writer.into_inner()).map_err(|e| AppError::msg(format!("OPF UTF-8 error: {e}")))
}

fn write_dc_fields(writer: &mut Writer<Vec<u8>>, meta: &NormalizedMetadata) -> AppResult<()> {
    let write_el = |w: &mut Writer<Vec<u8>>, tag: &str, val: &str| -> AppResult<()> {
        w.write_event(Event::Start(BytesStart::new(tag)))?;
        w.write_event(Event::Text(BytesText::new(val)))?;
        w.write_event(Event::End(BytesEnd::new(tag)))?;
        Ok(())
    };

    if let Some(title) = &meta.title {
        write_el(writer, "dc:title", title)?;
    }
    if let Some(author) = &meta.author {
        write_el(writer, "dc:creator", author)?;
    }
    if let Some(publisher) = &meta.publisher {
        write_el(writer, "dc:publisher", publisher)?;
    }
    if let Some(language) = &meta.language {
        write_el(writer, "dc:language", language)?;
    }
    if let Some(description) = &meta.description {
        write_el(writer, "dc:description", description)?;
    }
    for genre in &meta.genres {
        write_el(writer, "dc:subject", genre)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    pub fn build_minimal_epub_bytes(title: &str, author: &str) -> Vec<u8> {
        let mut cursor = std::io::Cursor::new(Vec::new());
        {
            let mut zip = ZipWriter::new(&mut cursor);
            let stored = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            let deflated = SimpleFileOptions::default();

            zip.start_file("mimetype", stored).unwrap();
            zip.write_all(b"application/epub+zip").unwrap();

            zip.start_file("META-INF/container.xml", deflated).unwrap();
            zip.write_all(
                br#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles>
    <rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/>
  </rootfiles>
</container>"#,
            )
            .unwrap();

            zip.start_file("OEBPS/content.opf", deflated).unwrap();
            let opf = format!(
                r#"<?xml version="1.0" encoding="utf-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>{title}</dc:title>
    <dc:creator>{author}</dc:creator>
    <dc:language>en</dc:language>
    <dc:identifier>9780141036144</dc:identifier>
  </metadata>
  <manifest>
    <item id="cover" href="cover.jpg" media-type="image/jpeg" properties="cover-image"/>
  </manifest>
  <spine/>
</package>"#
            );
            zip.write_all(opf.as_bytes()).unwrap();

            zip.start_file("OEBPS/cover.jpg", deflated).unwrap();
            zip.write_all(&[0xFF, 0xD8, 0xFF, 0xE0]).unwrap();

            zip.finish().unwrap();
        }
        cursor.into_inner()
    }

    #[test]
    fn parses_and_embeds_minimal_epub() {
        let dir = std::env::temp_dir().join(format!("libris-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("book.epub");
        std::fs::write(&path, build_minimal_epub_bytes("Dune", "Frank Herbert")).unwrap();

        assert!(is_valid_epub(&path));
        let parsed = parse_epub(&path).unwrap();
        assert_eq!(parsed.metadata.title.as_deref(), Some("Dune"));
        assert_eq!(parsed.metadata.author.as_deref(), Some("Frank Herbert"));
        assert_eq!(parsed.metadata.isbn_13.as_deref(), Some("9780141036144"));
        assert_eq!(parsed.metadata.language.as_deref(), Some("en"));
        assert!(parsed.cover_bytes.is_some());

        let mut updated = parsed.metadata;
        updated.title = Some("Dune (Revised)".to_owned());
        embed_metadata(&path, &updated).unwrap();

        let reparsed = parse_epub(&path).unwrap();
        assert_eq!(reparsed.metadata.title.as_deref(), Some("Dune (Revised)"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn decodes_xml_entities_without_truncation() {
        let dir = std::env::temp_dir().join(format!("libris-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("entities.epub");
        std::fs::write(
            &path,
            build_minimal_epub_bytes("War &amp; Peace: Ender&apos;s Edition", "Leo Tolstoy"),
        )
        .unwrap();

        let parsed = parse_epub(&path).unwrap();
        assert_eq!(parsed.metadata.title.as_deref(), Some("War & Peace: Ender's Edition"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
