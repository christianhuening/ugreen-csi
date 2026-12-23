//! Checks the documents for owners and programmers: every relative link leads somewhere, and the program accepts every
//! command that they show.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use clap::error::ErrorKind;
use clap::{CommandFactory, Parser};

use super::CommandLine;

const VOLUME: &str = "c49f7492-b056-5a64-bf87-0008eb674168";

/// The documents' code blocks and the rest of their text. Both are needed separately: a backtick means nothing in a
/// code block, and a command there has to be complete.
struct Document {
    path: PathBuf,
    code_blocks: Vec<String>,
    text: String,
}

fn documents() -> Vec<Document> {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut paths = vec![repository.join("README.md"), repository.join("SECURITY.md")];
    for entry in fs::read_dir(repository.join("docs")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|extension| extension == "md") {
            paths.push(path);
        }
    }
    paths.into_iter().map(read_document).collect()
}

fn read_document(path: PathBuf) -> Document {
    let content =
        fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    let (code_blocks, text) = split(&content);
    Document {
        path,
        code_blocks,
        text,
    }
}

/// Leaves out the code blocks in the language `text`: they show what a command prints.
fn split(content: &str) -> (Vec<String>, String) {
    let mut code_blocks = Vec::new();
    let mut text = String::new();
    for (index, part) in content.split("```").enumerate() {
        if index % 2 == 0 {
            text.push_str(part);
        } else if !part.starts_with("text\n") {
            code_blocks.push(part.to_string());
        }
    }
    (code_blocks, text)
}

/// What stands between single backticks.
fn code_spans(text: &str) -> impl Iterator<Item = &str> {
    text.split('`').skip(1).step_by(2)
}

/// The targets of all links `[text](target)`.
fn links(text: &str) -> impl Iterator<Item = &str> {
    text.split("](")
        .skip(1)
        .filter_map(|rest| rest.split_once(')').map(|(target, _rest)| target))
}

/// The names under which GitHub makes the headings of a document available to links.
fn anchors(text: &str) -> BTreeSet<String> {
    text.lines()
        .filter(|line| line.starts_with('#'))
        .map(|line| {
            line.trim_start_matches('#')
                .trim()
                .chars()
                .filter(|character| character.is_alphanumeric() || " -_".contains(*character))
                .map(|character| if character == ' ' { '-' } else { character })
                .flat_map(char::to_lowercase)
                .collect()
        })
        .collect()
}

/// The arguments of the program in a line of shell, if the line calls it: by its name, in a container or as an image.
fn arguments(line: &str) -> Option<Vec<&str>> {
    let mut words = line.split_whitespace();
    let mut previous = None;
    loop {
        let word = words.next()?;
        let is_called = matches!(previous, None | Some("--" | "ugreen-csi-agent"));
        if (word == "ugreen-csi" && is_called)
            || (word.starts_with("ghcr.io/") && word.contains("/ugreen-csi:"))
        {
            break;
        }
        previous = Some(word);
    }
    let arguments: Vec<&str> = words
        .take_while(|word| !["|", ">", "&&", ";"].contains(word))
        .map(|word| {
            // A placeholder or a variable stands for a volume.
            if word.starts_with(['<', '$']) || word.starts_with("\"$") {
                VOLUME
            } else {
                word
            }
        })
        .collect();
    (!arguments.is_empty()).then_some(arguments)
}

fn parse(arguments: &[&str]) -> Result<(), clap::Error> {
    let mut complete = vec!["ugreen-csi"];
    complete.extend(arguments);
    if arguments.starts_with(&["node", "abandon"]) {
        // In its container this comes from the environment.
        complete.push("--state-directory=/state");
    }
    match CommandLine::try_parse_from(complete) {
        Err(error)
            if !matches!(
                error.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            ) =>
        {
            Err(error)
        }
        Ok(_) | Err(_) => Ok(()),
    }
}

#[test]
fn links_lead_somewhere() {
    let mut checked = 0;
    for document in documents() {
        for link in links(&document.text).filter(|link| !link.contains("://")) {
            let (file, anchor) = link.split_once('#').unwrap_or((link, ""));
            let target = if file.is_empty() {
                document.path.clone()
            } else {
                document.path.parent().unwrap().join(file)
            };
            assert!(
                target.exists(),
                "{}: {link} does not exist",
                document.path.display()
            );
            assert!(
                anchor.is_empty() || anchors(&read_document(target).text).contains(anchor),
                "{}: {link} names no heading",
                document.path.display()
            );
            checked += 1;
        }
    }
    assert!(checked > 0);
}

/// Like [`arguments`], for a code span in the text, where `agent status` alone also names a command.
fn arguments_in_text(span: &str) -> Option<Vec<&str>> {
    let words: Vec<&str> = span.split_whitespace().collect();
    if words.len() > 1 && ["agent", "node"].contains(&words[0]) {
        return Some(words);
    }
    arguments(span)
}

#[test]
fn the_program_accepts_every_command() {
    let mut shown = BTreeSet::new();
    let mut check = |document: &Document, arguments: &[&str], may_be_incomplete: bool| {
        if let Err(error) = parse(arguments)
            && !(may_be_incomplete && error.kind() == ErrorKind::MissingRequiredArgument)
        {
            let command = arguments.join(" ");
            panic!("{}: ugreen-csi {command}: {error}", document.path.display());
        }
        shown.insert(
            arguments
                .iter()
                .take(2)
                .copied()
                .collect::<Vec<_>>()
                .join(" "),
        );
    };
    for document in documents() {
        let blocks = document.code_blocks.join("\n").replace("\\\n", " ");
        for arguments in blocks.lines().filter_map(arguments) {
            check(&document, &arguments, false);
        }
        for arguments in code_spans(&document.text).filter_map(arguments_in_text) {
            check(&document, &arguments, true);
        }
    }

    let command_line = CommandLine::command();
    for part in ["agent", "node"] {
        let subcommands = command_line
            .find_subcommand(part)
            .unwrap()
            .get_subcommands();
        for subcommand in subcommands.filter(|subcommand| !subcommand.is_hide_set()) {
            let name = format!("{part} {}", subcommand.get_name());
            assert!(
                shown.contains(&name),
                "no document shows `ugreen-csi {name}`"
            );
        }
    }
}

#[test]
fn commands_are_found_in_every_form() {
    for (line, expected) in [
        ("ugreen-csi agent status", Some(vec!["agent", "status"])),
        (
            "sudo docker exec ugreen-csi-agent ugreen-csi agent volumes | grep web",
            Some(vec!["agent", "volumes"]),
        ),
        (
            "kubectl exec pod --container driver -- ugreen-csi node abandon <volume>",
            Some(vec!["node", "abandon", VOLUME]),
        ),
        (
            "docker run --volume /volume1/ugreen-csi:/volume1/ugreen-csi ghcr.io/example/ugreen-csi:1.0.0 --version",
            Some(vec!["--version"]),
        ),
        ("docker create ghcr.io/example/ugreen-csi:1.0.0", None),
        (
            "helm install ugreen-csi oci://ghcr.io/example/charts/ugreen-csi",
            None,
        ),
        (
            "sed 's|example/ugreen-csi:[^ ]*|example/ugreen-csi:1.0.0|' compose.yaml",
            None,
        ),
        ("ugreen-csi", None),
    ] {
        assert_eq!(arguments(line), expected, "{line}");
    }
    assert!(parse(&["agent", "destroy"]).is_err());
    let expected = BTreeSet::from(["a-pod-is-stuck-what-now".to_string()]);
    assert_eq!(anchors("text\n## A `pod` is stuck: what now?\n"), expected);
}
