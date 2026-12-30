//! Files on the clipboard, in the formats Linux file managers and toolkits exchange them in.
//!
//! A file manager that copies files offers them as `text/uri-list` (RFC 2483, one `file://` URI a line) and as
//! `x-special/gnome-copied-files` (the word `copy` or `cut`, then one URI a line), which GTK and Qt programs, Nautilus, Dolphin,
//! Nemo and Thunar read. GPUI's Linux clipboard held text and images only, so files copied in an app were not seen by any other
//! program, and files copied in another program reached the app as their names in text at best. macOS already carries
//! `ClipboardEntry::ExternalPaths` both ways (`gpui_platform_macos::pasteboard`).

use std::path::PathBuf;

use gpui::{ClipboardEntry, ClipboardItem, ClipboardString, ExternalPaths};
use smallvec::SmallVec;
use url::Url;

/// RFC 2483 file list.
pub(crate) const URI_LIST_MIME_TYPE: &str = "text/uri-list";
/// GNOME's list, also read by KDE and others: `copy` or `cut` on the first line.
pub(crate) const GNOME_COPIED_FILES_MIME_TYPE: &str = "x-special/gnome-copied-files";

/// The files an item holds, if it holds any: its first `ExternalPaths` entry.
pub(crate) fn paths_of(item: &ClipboardItem) -> Option<&ExternalPaths> {
    item.entries().iter().find_map(|entry| match entry {
        ClipboardEntry::ExternalPaths(paths) => (!paths.paths().is_empty()).then_some(paths),
        ClipboardEntry::Image(_) | ClipboardEntry::String(_) => None,
    })
}

/// The URIs of `paths`, one a line with CRLF ends as RFC 2483 asks. A path that is not absolute has no URI and is left out.
pub(crate) fn uri_list(paths: &ExternalPaths) -> String {
    uris(paths).fold(String::new(), |mut list, uri| {
        list.push_str(&uri);
        list.push_str("\r\n");
        list
    })
}

/// GNOME's list for files that are copied: `copy`, then one URI a line.
pub(crate) fn gnome_copied_files(paths: &ExternalPaths) -> String {
    std::iter::once("copy".to_string())
        .chain(uris(paths))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The paths as text, one a line, for a program that asks for text.
pub(crate) fn plain_text(paths: &ExternalPaths) -> String {
    paths
        .paths()
        .iter()
        .map(|path| path.to_string_lossy())
        .collect::<Vec<_>>()
        .join("\n")
}

/// What to answer a program that asks for `mime_type` while `item` is on the clipboard: the file formats for an item with files,
/// its text otherwise (and for the text formats).
pub(crate) fn bytes_for(item: &ClipboardItem, mime_type: &str) -> Option<Vec<u8>> {
    match paths_of(item) {
        Some(paths) => Some(
            match mime_type {
                URI_LIST_MIME_TYPE => uri_list(paths),
                GNOME_COPIED_FILES_MIME_TYPE => gnome_copied_files(paths),
                _ => item
                    .entries()
                    .iter()
                    .find_map(text_of)
                    .unwrap_or_else(|| plain_text(paths)),
            }
            .into_bytes(),
        ),
        None => item.text().map(String::into_bytes),
    }
}

fn text_of(entry: &ClipboardEntry) -> Option<String> {
    match entry {
        ClipboardEntry::String(string) => Some(string.text().clone()),
        ClipboardEntry::ExternalPaths(_) | ClipboardEntry::Image(_) => None,
    }
}

fn uris(paths: &ExternalPaths) -> impl Iterator<Item = String> + '_ {
    paths
        .paths()
        .iter()
        .filter_map(|path| Url::from_file_path(path).ok())
        .map(String::from)
}

/// The local files of a `text/uri-list` or `x-special/gnome-copied-files` list. Comment lines (`#`), the `copy` or `cut` line,
/// and URIs that are not `file://` ones (a web address, a `smb://` share) are skipped.
pub(crate) fn paths_from_list(list: &str) -> SmallVec<[PathBuf; 2]> {
    list.lines()
        .map(str::trim)
        .filter(|line| {
            !line.is_empty() && !line.starts_with('#') && *line != "copy" && *line != "cut"
        })
        .filter_map(|line| Url::parse(line).ok())
        .filter(|url| url.scheme() == "file")
        .filter_map(|url| url.to_file_path().ok())
        .collect()
}

/// The item for files another program put on the clipboard: the files, and their paths as text so a text field can paste them,
/// as the macOS pasteboard gives them. `None` for a list with no local file.
pub(crate) fn item_from_list(list: &str) -> Option<ClipboardItem> {
    let paths = ExternalPaths(paths_from_list(list));
    if paths.paths().is_empty() {
        return None;
    }
    let text = plain_text(&paths);
    Some(ClipboardItem {
        entries: vec![
            ClipboardEntry::ExternalPaths(paths),
            ClipboardEntry::String(ClipboardString::new(text)),
        ],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(paths: &[&str]) -> ExternalPaths {
        ExternalPaths(paths.iter().map(PathBuf::from).collect())
    }

    #[test]
    fn files_are_offered_as_uri_list_gnome_list_and_text() {
        let paths = files(&["/home/a/one.txt", "/home/a/with space é.png"]);
        assert_eq!(
            uri_list(&paths),
            "file:///home/a/one.txt\r\nfile:///home/a/with%20space%20%C3%A9.png\r\n"
        );
        assert_eq!(
            gnome_copied_files(&paths),
            "copy\nfile:///home/a/one.txt\nfile:///home/a/with%20space%20%C3%A9.png"
        );
        let item = ClipboardItem {
            entries: vec![ClipboardEntry::ExternalPaths(paths)],
        };
        assert_eq!(
            bytes_for(&item, "text/plain;charset=utf-8").unwrap(),
            b"/home/a/one.txt\n/home/a/with space \xC3\xA9.png"
        );
        assert!(
            bytes_for(&item, URI_LIST_MIME_TYPE)
                .unwrap()
                .starts_with(b"file:///home/a/one.txt\r\n")
        );
    }

    #[test]
    fn text_without_files_is_sent_as_before() {
        let item = ClipboardItem::new_string("hello".into());
        assert_eq!(bytes_for(&item, "UTF8_STRING").unwrap(), b"hello");
        assert_eq!(bytes_for(&item, URI_LIST_MIME_TYPE).unwrap(), b"hello");
        assert!(paths_of(&item).is_none());
    }

    #[test]
    fn lists_from_other_programs_give_their_local_files() {
        // Nautilus and Dolphin: GNOME's list with "cut"; a uri-list with a comment, CRLF ends and a web address
        let gnome = "cut\nfile:///tmp/a%20b.txt\nfile:///tmp/c";
        assert_eq!(
            paths_from_list(gnome).to_vec(),
            vec![PathBuf::from("/tmp/a b.txt"), PathBuf::from("/tmp/c")]
        );
        let uris =
            "# a comment\r\nfile:///tmp/x\r\nhttps://example.com/y\r\nsmb://server/share/z\r\n";
        assert_eq!(
            paths_from_list(uris).to_vec(),
            vec![PathBuf::from("/tmp/x")]
        );
        let item = item_from_list(uris).unwrap();
        assert_eq!(paths_of(&item).unwrap().paths(), &[PathBuf::from("/tmp/x")]);
        assert_eq!(item.text().as_deref(), Some("/tmp/x"));
        assert!(item_from_list("https://example.com\n").is_none());
    }
}
