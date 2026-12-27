//! Keeps the code around an edit on the lines the full build had it on.
//!
//! rustc remembers where each piece of code is, so an added line makes it compile every function below that line again.
//! A patch therefore compiles a copy of the file with the added lines folded into the one before them. The rest of the
//! workspace is linked beside that copy, and rustc reaches both through one steady link: the copy's path has to be the
//! one the full build compiled.
//!
//! Until the next full build, a panic in folded code names the line it was folded into.

use anyhow::Result;
use proc_macro2::{Delimiter, TokenStream, TokenTree};
use similar::{DiffTag, TextDiff};
use std::{
    collections::{BTreeSet, HashMap},
    ops::Range,
    path::{Path, PathBuf},
    str::FromStr,
    time::SystemTime,
};

/// The mirror's folders: when each changed in the workspace, and what in it isn't a link.
pub(crate) type Mirrored = HashMap<PathBuf, (SystemTime, Vec<PathBuf>)>;

/// Bring the mirror of `workspace` in `mirror` up to date. `before` has the files edited since the full build, with their
/// text back then, and `entries` the folders their crates start in, which may be others.
pub(crate) fn update_mirror(
    mirror: &Path,
    workspace: &Path,
    before: &HashMap<PathBuf, String>,
    entries: &BTreeSet<&Path>,
    mirrored: &mut Mirrored,
) -> Result<()> {
    let edited: HashMap<&Path, &String> = before
        .iter()
        .filter_map(|(path, text)| Some((path.strip_prefix(workspace).ok()?, text)))
        .collect();
    // Parents come before what is in them.
    let folders: BTreeSet<&Path> = edited
        .keys()
        .flat_map(|path| path.ancestors().skip(1))
        .chain(
            entries
                .iter()
                .filter_map(|it| it.strip_prefix(workspace).ok())
                .flat_map(Path::ancestors),
        )
        .collect();

    for folder in &folders {
        let copy = mirror.join(folder);
        // Reading every folder above an edited file takes a second where the disk is busy.
        let changed = workspace
            .join(folder)
            .metadata()
            .and_then(|it| it.modified());
        let own = folders.iter().chain(edited.keys());
        let mut own: Vec<_> = own
            .filter(|it| it.parent() == Some(folder))
            .map(|it| it.to_path_buf())
            .collect();
        own.sort();
        let state = changed.ok().map(|changed| (changed, own));
        // A link here would lead what is written below into the workspace.
        let is_own = copy.symlink_metadata().is_ok_and(|it| it.is_dir());
        if is_own && state.is_some() && mirrored.get(*folder) == state.as_ref() {
            continue;
        }
        mirrored.remove(*folder);
        if !is_own {
            discard(&copy)?;
            std::fs::create_dir_all(&copy)?;
        }
        let Ok(entries) = std::fs::read_dir(workspace.join(folder)) else {
            continue;
        };
        let names: BTreeSet<_> = entries.flatten().map(|it| it.file_name()).collect();
        for old in std::fs::read_dir(&copy)?.flatten() {
            if !names.contains(&old.file_name()) {
                discard(&old.path())?;
            }
        }
        for name in names {
            let path = folder.join(name);
            if !folders.contains(path.as_path()) && !edited.contains_key(path.as_path()) {
                link(&workspace.join(&path), &mirror.join(&path))?;
            }
        }
        if let Some(state) = state {
            mirrored.insert(folder.to_path_buf(), state);
        }
    }

    for (path, before) in edited {
        let (source, copy) = (workspace.join(path), mirror.join(path));
        let Ok(text) = std::fs::read_to_string(&source) else {
            discard(&copy)?;
            continue;
        };
        let Some(folded) = fold(before, &text) else {
            link(&source, &copy)?;
            continue;
        };
        if copy.is_symlink() {
            discard(&copy)?;
        }
        if std::fs::read_to_string(&copy).ok().as_ref() != Some(&folded) {
            std::fs::write(&copy, folded)?;
        }
    }
    Ok(())
}

fn discard(path: &Path) -> std::io::Result<()> {
    match path.symlink_metadata() {
        Ok(it) if it.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(_) => Ok(()),
    }
}

fn link(target: &Path, at: &Path) -> std::io::Result<()> {
    if std::fs::read_link(at).ok().as_deref() != Some(target) {
        discard(at)?;
        crate::rustcwrapper::point_link(at, target)?;
    }
    Ok(())
}

/// `new` with every line it shares with `old` on the line number it has there, or nothing if that can't be done without
/// changing the code.
fn fold(old: &str, new: &str) -> Option<String> {
    // The lexer keeps every text it has seen for as long as its thread lives.
    std::thread::scope(|it| it.spawn(|| fold_lines(old, new)).join().ok().flatten())
}

fn fold_lines(old: &str, new: &str) -> Option<String> {
    let code = TokenStream::from_str(new).ok()?;
    let mut pieces = vec![];
    collect(code.clone(), new, &mut pieces);

    let diff = TextDiff::from_lines(old, new);
    let new_lines: Vec<&str> = new.lines().collect();
    let mut lines: Vec<String> = vec![];
    // Code that has no line before it to go to.
    let mut leading = None;
    for op in diff.ops() {
        let (was, now) = (op.old_range().len(), op.new_range());
        let kept = now.len().min(was);
        if op.tag() == DiffTag::Equal || now.len() <= was {
            lines.extend(new_lines[now].iter().map(|it| it.to_string()));
            lines.extend(std::iter::repeat_n(String::new(), was - kept));
        } else if was > 0 {
            let last = now.start + was - 1;
            lines.extend(new_lines[now.start..last].iter().map(|it| it.to_string()));
            lines.push(join(new, &pieces, last..now.end)?);
        } else {
            let added = join(new, &pieces, now.clone())?;
            match lines.last_mut() {
                _ if added.is_empty() => {}
                Some(line) => {
                    // A comment at its end would swallow what follows.
                    let bare = join(new, &pieces, now.start.saturating_sub(1)..now.start)?;
                    if line.contains("//") || line.contains("/*") {
                        let indent = line.len() - line.trim_start().len();
                        *line = format!("{}{bare}", " ".repeat(indent));
                    }
                    line.push(' ');
                    line.push_str(&added);
                }
                None => leading = Some(added),
            }
        }
        if let (Some(added), Some(line)) = (&leading, lines.first_mut()) {
            *line = format!("{added} {line}");
            leading = None;
        }
    }
    if leading.is_some() || lines.len() != old.lines().count() {
        return None;
    }

    let folded = lines.join("\n") + "\n";
    let same = TokenStream::from_str(&folded).ok()?.to_string() == code.to_string();
    same.then_some(folded)
}

/// A token as it stands in the source.
struct Piece {
    line: usize,
    bytes: Range<usize>,
    /// What to write instead, for a doc comment.
    doc: Option<String>,
}

fn collect(tokens: TokenStream, source: &str, pieces: &mut Vec<Piece>) {
    let mut tokens = tokens.into_iter().peekable();
    while let Some(token) = tokens.next() {
        let span = token.span();
        let (line, bytes) = (span.start().line - 1, span.byte_range());
        let text = source.get(bytes.clone()).unwrap_or_default();
        if text.starts_with("//") || text.starts_with("/*") {
            // The lexer turns a doc comment into the tokens of `#[doc = "…"]`, which all have the comment's span.
            let mut doc = token.to_string();
            while let Some(more) = tokens.next_if(|it| it.span().byte_range() == bytes) {
                doc.push(' ');
                doc.push_str(&more.to_string());
                if matches!(more, TokenTree::Group(_)) {
                    break;
                }
            }
            pieces.push(Piece {
                line,
                bytes,
                doc: Some(doc),
            });
            continue;
        }
        let TokenTree::Group(group) = token else {
            pieces.push(Piece {
                line,
                bytes,
                doc: None,
            });
            continue;
        };
        let delimiter = |span: proc_macro2::Span| Piece {
            line: span.start().line - 1,
            bytes: span.byte_range(),
            doc: None,
        };
        let bare = group.delimiter() == Delimiter::None;
        if !bare {
            pieces.push(delimiter(group.span_open()));
        }
        collect(group.stream(), source, pieces);
        if !bare {
            pieces.push(delimiter(group.span_close()));
        }
    }
}

/// The code on some lines as one line, without comments.
fn join(source: &str, pieces: &[Piece], lines: Range<usize>) -> Option<String> {
    let from = pieces.partition_point(|it| it.line < lines.start);
    let to = pieces.partition_point(|it| it.line < lines.end);
    let mut joined = String::new();
    for (at, piece) in pieces[from..to].iter().enumerate() {
        if at > 0 {
            let before = &pieces[from + at - 1];
            let gap = source.get(before.bytes.end..piece.bytes.start)?;
            let as_is = !gap.contains(['\n', '/']);
            joined.push_str(if as_is { gap } else { " " });
        }
        match &piece.doc {
            Some(doc) => joined.push_str(doc),
            None => joined.push_str(source.get(piece.bytes.clone())?),
        }
    }
    // A text over several lines stays as it is.
    (!joined.contains('\n')).then_some(joined)
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD: &str =
        "use a::B;\n\n/// Adds.\nfn add(x: u32) -> u32 {\n    x + 1 // one\n}\n\nfn last() {}\n";

    fn folded(new: &str) -> String {
        let folded = fold(OLD, new).unwrap();
        assert_eq!(folded.lines().count(), OLD.lines().count(), "{folded}");
        let tokens = |code: &str| TokenStream::from_str(code).unwrap().to_string();
        assert_eq!(tokens(&folded), tokens(new));
        folded
    }

    fn line_of(text: &str, code: &str) -> usize {
        text.lines().position(|it| it.contains(code)).unwrap()
    }

    #[test]
    fn added_code_moves_nothing() {
        for new in [
            OLD.replace("fn last", "/// Two\n/// lines.\nfn more() -> u32 {\n    // why\n    2 /* two */\n}\n\nfn last"),
            OLD.replace("x + 1 // one", "x + 1 // one\n        + 2"),
            OLD.replace("    x + 1 // one\n", "    let y = x; // y\n    let z = y;\n    z\n        + 1\n"),
            OLD.replace("use a::B;", "use a::B; // b\nuse a::C;\nconst D: &str = \"// no comment\";"),
            format!("//! The file.\n\nuse a::A;\n{OLD}"),
        ] {
            let folded = folded(&new);
            assert_eq!(line_of(&folded, "fn last"), 7, "{folded}");
        }
    }

    #[test]
    fn removed_code_moves_nothing() {
        let folded = folded(&OLD.replace("/// Adds.\n", "").replace("use a::B;\n", ""));
        assert_eq!(line_of(&folded, "fn add"), 3);
        assert_eq!(line_of(&folded, "fn last"), 7);
    }

    #[test]
    fn a_new_comment_changes_nothing() {
        let new = OLD.replace("fn last", "// Why this is last.\nfn last");
        assert_eq!(folded(&new), OLD);
    }

    #[test]
    fn what_cannot_be_folded_is_left_alone() {
        assert_eq!(
            fold(
                OLD,
                &OLD.replace("fn last", "const A: &str = \"a\n  b\";\nfn last")
            ),
            None
        );
        assert_eq!(fold(OLD, "fn broken( {"), None);
        assert_eq!(fold("", "fn a() {}\n"), None);
    }

    #[cfg(unix)]
    #[test]
    fn the_mirror_follows_the_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let (workspace, mirror) = (tmp.path().join("ws"), tmp.path().join("mirror"));
        let file = workspace.join("a/b/lib.rs");
        std::fs::create_dir_all(workspace.join("a/other")).unwrap();
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(workspace.join("a/other/x.rs"), "x").unwrap();
        std::fs::write(workspace.join("a/b/gone.rs"), "gone").unwrap();
        std::fs::write(&file, format!("{OLD}fn more() {{}}\n")).unwrap();
        let before = HashMap::from([(file.clone(), OLD.to_string())]);
        let mut mirrored = Mirrored::default();
        let none = BTreeSet::new();
        let read = |path: &str| std::fs::read_to_string(mirror.join(path)).ok();

        update_mirror(&mirror, &workspace, &before, &none, &mut mirrored).unwrap();
        assert_eq!(read("a/other/x.rs").unwrap(), "x");
        assert_eq!(read("a/b/gone.rs").unwrap(), "gone");
        assert_eq!(
            read("a/b/lib.rs").unwrap(),
            OLD.replace("fn last() {}", "fn last() {} fn more() {}")
        );

        // Files come and go, and a file that can't be folded is read where it is.
        std::fs::remove_file(workspace.join("a/b/gone.rs")).unwrap();
        std::fs::write(workspace.join("a/b/new.rs"), "new").unwrap();
        std::fs::write(&file, "fn broken( {").unwrap();
        update_mirror(&mirror, &workspace, &before, &none, &mut mirrored).unwrap();
        assert_eq!(read("a/b/gone.rs"), None);
        assert_eq!(read("a/b/new.rs").unwrap(), "new");
        assert!(mirror.join("a/b/lib.rs").is_symlink());

        // The sources are never written to.
        std::fs::write(&file, OLD).unwrap();
        update_mirror(&mirror, &workspace, &before, &none, &mut mirrored).unwrap();
        assert!(!mirror.join("a/b/lib.rs").is_symlink());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), OLD);

        // A file that is edited later takes the place of its link, and the one before gets its link back.
        let other = workspace.join("a/other/x.rs");
        let later = HashMap::from([(other.clone(), OLD.to_string())]);
        std::fs::write(&other, OLD).unwrap();
        update_mirror(&mirror, &workspace, &later, &none, &mut mirrored).unwrap();
        assert!(!mirror.join("a/other").is_symlink() && !mirror.join("a/other/x.rs").is_symlink());
        assert!(mirror.join("a/b").is_symlink());
        assert_eq!(read("a/b/lib.rs").unwrap(), OLD);
        update_mirror(&mirror, &workspace, &before, &none, &mut mirrored).unwrap();
        assert!(mirror.join("a/other").is_symlink());
        assert!(!mirror.join("a/b").is_symlink() && !mirror.join("a/b/lib.rs").is_symlink());
    }

    #[cfg(unix)]
    #[test]
    fn a_module_outside_its_crates_folder_is_read_from_the_mirror() {
        let tmp = tempfile::tempdir().unwrap();
        let (workspace, mirror) = (tmp.path().join("ws"), tmp.path().join("mirror"));
        let (file, entry) = (workspace.join("dev/a/part.rs"), workspace.join("-crates/a"));
        std::fs::create_dir_all(&entry).unwrap();
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(
            entry.join("-lib.rs"),
            "#[path = \"../../dev/a/part.rs\"]\nmod part;",
        )
        .unwrap();
        std::fs::write(&file, format!("{OLD}fn more() {{}}\n")).unwrap();
        let before = HashMap::from([(file, OLD.to_string())]);
        let entries = BTreeSet::from([entry.as_path()]);
        update_mirror(
            &mirror,
            &workspace,
            &before,
            &entries,
            &mut Mirrored::default(),
        )
        .unwrap();
        assert!(mirror.join("-crates/a/-lib.rs").is_symlink());
        assert_eq!(
            std::fs::read_to_string(mirror.join("-crates/a/../../dev/a/part.rs")).unwrap(),
            OLD.replace("fn last() {}", "fn last() {} fn more() {}")
        );
    }
}
