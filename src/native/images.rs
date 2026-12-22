//! Images in agent replies and tool results. Only the sandbox interprets a
//! sandbox: path. Tern receives a content-addressed blob, never a file path.

use std::ops::Range;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use percent_encoding::percent_decode_str;
use pulldown_cmark::{Event, Parser, Tag, TagEnd};
use serde_json::Value;
use tern_sdk::{Session, Waker, wire::MAX_BLOB};

use super::clipboard::{png_size, sniff};
use super::model::{Entry, ToolContent, Transcript};
use super::view::Msg;
use crate::sbx::Sbx;

#[derive(Clone, Debug, PartialEq)]
pub struct Preview {
    pub name: String,
    pub blob: String,
    pub dims: Option<(u32, u32)>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Source {
    Sandbox(String),
    Encoded(String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum State {
    Pending(Source),
    Loading,
    Ready(Preview),
    Failed(&'static str),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Inline {
    pub name: String,
    pub state: State,
}

impl Inline {
    pub fn acp(block: &Value) -> Self {
        let state = match block["data"].as_str() {
            Some(data) if data.len() > MAX_BLOB.div_ceil(3) * 4 => State::Failed(TOO_LARGE),
            Some(data) => State::Pending(Source::Encoded(data.into())),
            None => State::Failed("Missing image data"),
        };
        Self { name: "Image".into(), state }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Reply {
    pub text: String,
    pub images: Vec<(Range<usize>, Inline)>,
}

impl Reply {
    /// ACP can split an image anywhere, including in its scheme. Parse the
    /// assembled Markdown so fenced examples and escaped images stay literal.
    pub fn push(&mut self, chunk: &str) {
        self.text.push_str(chunk);
        if !chunk.contains([')', ']']) || !self.text.contains("sandbox:/") {
            return;
        }
        let mut images = Vec::new();
        let mut events = Parser::new(&self.text).into_offset_iter();
        while let Some((event, range)) = events.next() {
            let Event::Start(Tag::Image { dest_url, .. }) = event else { continue };
            let mut alt = String::new();
            let mut depth = 1;
            for (event, _) in events.by_ref() {
                match event {
                    Event::Start(Tag::Image { .. }) => depth += 1,
                    Event::End(TagEnd::Image) => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    Event::Text(s) | Event::Code(s) => alt.push_str(&s),
                    _ => {}
                }
            }
            let Some(path) = dest_url.strip_prefix("sandbox:") else { continue };
            if !path.starts_with('/') || path.starts_with("//") {
                continue;
            }
            let Ok(path) = percent_decode_str(path).decode_utf8() else { continue };
            if path.contains(char::is_control) {
                continue;
            }
            if alt.is_empty() {
                alt = path.rsplit('/').next().unwrap_or("Image").to_string();
            }
            let state = State::Pending(Source::Sandbox(path.into_owned()));
            images.push((range, Inline { name: alt, state }));
        }
        // Appending text must not reload images already displayed.
        for ((old, image), (new, replacement)) in self.images.iter_mut().zip(&mut images) {
            if old == new {
                std::mem::swap(image, replacement);
            }
        }
        self.images = images;
    }
}

const TOO_LARGE: &str = "Image exceeds Tern’s 16 MiB limit";
type Loaded = Result<(Vec<u8>, &'static str), &'static str>;

fn load(source: Source, sandbox: Option<(Sbx, String)>) -> Loaded {
    let bytes = match source {
        Source::Encoded(data) => STANDARD.decode(data).map_err(|_| "Invalid image data")?,
        Source::Sandbox(path) => {
            let (sbx, name) = sandbox.ok_or("Sandbox unavailable")?;
            sbx.read_bytes(&name, &path, MAX_BLOB + 1).map_err(|_| "Could not read sandbox image")?
        }
    };
    if bytes.len() > MAX_BLOB {
        return Err(TOO_LARGE);
    }
    let mime = sniff(&bytes).ok_or("Unsupported image format")?;
    Ok((bytes, mime))
}

/// The images of the conversation and of its subagents'.
fn images(t: &mut Transcript) -> impl Iterator<Item = &mut Inline> {
    let agents = t.agents.iter_mut().flat_map(|agent| agent.talk.entries.iter_mut());
    t.entries.iter_mut().chain(agents).flat_map(|entry| {
        let mut one = None;
        let mut markdown = &mut [][..];
        let mut content = &mut [][..];
        match entry {
            Entry::Image(image) => one = Some(image),
            Entry::Agent(reply) => markdown = reply.images.as_mut_slice(),
            Entry::Tool(tool) => content = tool.content.as_mut_slice(),
            _ => {}
        }
        one.into_iter().chain(markdown.iter_mut().map(|(_, image)| image)).chain(content.iter_mut().filter_map(
            |item| match item {
                ToolContent::Image(image) => Some(image),
                _ => None,
            },
        ))
    })
}

/// One transfer at a time bounds memory and concurrent sbx processes. If a
/// session resets or a tool replaces its output, its Loading entry disappears
/// and the result is discarded before starting another job.
#[derive(Default)]
pub struct Loader(Option<Receiver<Loaded>>);

impl Loader {
    pub fn poll(
        &mut self,
        t: &mut Transcript,
        session: &mut Session<Msg>,
        sandbox: Option<(&Sbx, &str)>,
        waker: Option<&Waker>,
    ) -> bool {
        let mut changed = false;
        if let Some(rx) = &self.0 {
            let result = match rx.try_recv() {
                Ok(result) => result,
                Err(TryRecvError::Empty) => return false,
                Err(TryRecvError::Disconnected) => Err("Image loader stopped"),
            };
            self.0 = None;
            if let Some(image) = images(t).find(|i| matches!(i.state, State::Loading)) {
                image.state = match result.and_then(|(bytes, mime)| {
                    let dims = png_size(&bytes);
                    let blob = session.blob(bytes, Some(mime)).map_err(|_| "Could not display image")?;
                    Ok(Preview { name: image.name.clone(), dims, blob })
                }) {
                    Ok(preview) => State::Ready(preview),
                    Err(reason) => State::Failed(reason),
                };
                changed = true;
            }
        }
        for image in images(t) {
            if !matches!(image.state, State::Pending(_)) {
                continue;
            }
            if !session.caps().has_feature("blobs") {
                image.state = State::Failed("Terminal does not support image previews");
                changed = true;
                continue;
            }
            let State::Pending(source) = std::mem::replace(&mut image.state, State::Loading) else { unreachable!() };
            let sandbox = sandbox.map(|(sbx, name)| (sbx.clone(), name.to_owned()));
            let waker = waker.cloned();
            let (tx, rx) = mpsc::channel();
            self.0 = Some(rx);
            thread::spawn(move || {
                let _ = tx.send(load(source, sandbox));
                if let Some(waker) = waker {
                    waker.wake();
                }
            });
            break;
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streamed_images_preserve_text_and_ignore_markdown_examples() {
        let mut reply = Reply::default();
        for chunk in [
            "`![code](sandbox:/ignore.png)`\n\n```md\n![example](sandbox:/example.png)\n```\n",
            "![host](file:///tmp/x.png) ![remote](https://example.org/a.png) ",
            "![bad](sandbox://server/file) ![nul](sandbox:/tmp/%00) ",
            "![A *plot*](sand",
            "box:/tmp/my%20plot(2).png",
        ] {
            reply.push(chunk);
            assert!(reply.images.is_empty());
        }
        reply.push(")");
        let (range, image) = &mut reply.images[0];
        assert_eq!(&reply.text[range.clone()], "![A *plot*](sandbox:/tmp/my%20plot(2).png)");
        assert_eq!(image.name, "A plot");
        assert_eq!(image.state, State::Pending(Source::Sandbox("/tmp/my plot(2).png".into())));
        image.state = State::Loading;
        reply.push(" after ![](sandbox:/tmp/next.jpg) done");
        assert_eq!(reply.images.len(), 2);
        assert_eq!(reply.images[0].1.state, State::Loading);
        assert_eq!(reply.images[1].1.name, "next.jpg");
    }

    #[test]
    fn invalid_or_missing_data_is_not_an_image() {
        assert!(load(Source::Encoded("???".into()), None).is_err());
        assert!(load(Source::Encoded(STANDARD.encode(b"plain text")), None).is_err());
        assert!(load(Source::Sandbox("/etc/passwd".into()), None).is_err());
        assert!(matches!(Inline::acp(&serde_json::json!({})).state, State::Failed(_)));
    }

    #[test]
    fn oversized_blocks_are_rejected_before_decode() {
        let block = serde_json::json!({"data": "A".repeat(MAX_BLOB.div_ceil(3)*4+1)});
        assert_eq!(Inline::acp(&block).state, State::Failed(TOO_LARGE));
    }

    #[cfg(unix)]
    #[test]
    fn sandbox_reads_are_binary_bounded_and_pass_paths_as_arguments() {
        use std::{fs, os::unix::fs::PermissionsExt};
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("sbx");
        fs::write(
            &bin,
            r#"#!/bin/sh
[ "$1" = exec ] && [ "$2" = test-box ] || exit 1
shift 2
if [ "$1" = timeout ]; then shift 2; fi
exec "$@"
"#,
        )
        .unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        let sbx = Sbx::with_bin(bin.to_str().unwrap());
        let file = tmp.path().join("test $(false) ' ;.png");
        let bytes = b"\x89PNG\r\n\x1a\n\0\xff";
        fs::write(&file, bytes).unwrap();
        let path = file.to_str().unwrap();
        assert_eq!(sbx.read_bytes("test-box", path, 3).unwrap(), &bytes[..3]);
        let (data, mime) = load(Source::Sandbox(path.into()), Some((sbx.clone(), "test-box".into()))).unwrap();
        assert_eq!(data, bytes);
        assert_eq!(mime, "image/png");
        fs::remove_file(&file).unwrap();
        assert!(sbx.read_bytes("test-box", path, 3).is_err());
    }
}
