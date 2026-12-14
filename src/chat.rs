//! Chat between the viewers and the streamer.
//!
//! It has its own stream inside the same connection. A version without chat never opens
//! or accepts that stream, so the video keeps working between old and new versions.

use anyhow::{Result, ensure};
use iroh::endpoint::{RecvStream, SendStream};
use tokio::sync::mpsc::UnboundedReceiver;

use crate::lang::tr;
use crate::settings;

/// In characters.
pub const MAX_TEXT: usize = 300;
pub const MAX_NAME: usize = 24;
/// A character takes 4 bytes at most. More than this is surely foreign data.
const MAX_BYTES: usize = MAX_TEXT * 4;

#[derive(Clone, Debug, PartialEq)]
pub struct Message {
    pub from: String,
    pub text: String,
}

/// What the viewer's window learns from the network.
pub enum News {
    /// The streamer has a chat too.
    Ready,
    Message(Message),
}

/// The viewer's side of the chat.
pub struct Desk {
    /// May be empty, then the streamer gives a number.
    pub name: String,
    pub outgoing: UnboundedReceiver<String>,
    pub on_news: Box<dyn Fn(News) + Send + Sync>,
}

/// The name chosen in the settings, possibly empty.
pub fn own_name() -> String {
    clean_name(&settings::read("name").unwrap_or_default())
}

/// The same for the streamer, who always has a name.
pub fn streamer_name() -> String {
    Some(own_name()).filter(|name| !name.is_empty()).unwrap_or(tr("Streamer", "Стример").into())
}

/// The text comes from another computer: it must not break our lines or take up the whole screen.
pub fn clean(text: &str, limit: usize) -> String {
    let text: String =
        text.trim().chars().map(|c| if c.is_control() { ' ' } else { c }).take(limit).collect();
    text.trim().to_owned()
}

/// A colon separates the name from the text when a message is printed.
pub fn clean_name(name: &str) -> String {
    clean(&name.replace(':', ""), MAX_NAME)
}

pub async fn write_text(stream: &mut SendStream, text: &str) -> Result<()> {
    let mut data = (text.len() as u16).to_le_bytes().to_vec();
    data.extend(text.as_bytes());
    stream.write_all(&data).await?;
    Ok(())
}

pub async fn read_text(stream: &mut RecvStream) -> Result<String> {
    let mut len = [0; 2];
    stream.read_exact(&mut len).await?;
    let len = u16::from_le_bytes(len) as usize;
    ensure!(len <= MAX_BYTES, "a chat message is too long: {len} bytes");
    let mut data = vec![0; len];
    stream.read_exact(&mut data).await?;
    Ok(String::from_utf8_lossy(&data).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn foreign_text_is_cleaned() {
        assert_eq!(clean("  hi\r\nthere\u{7} ", 100), "hi  there");
        assert_eq!(clean("привет", 3), "при");
        assert_eq!(clean(" \n ", 100), "");
        assert_eq!(clean_name(" Link: me"), "Link me");
    }
}
