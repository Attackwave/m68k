//! A filter between the client's output and the protocol library, which ends
//! the session without a word at the first frame it cannot decode.

use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt,
};

/// Longest message accepted; anything longer is skipped.
const MAX_MESSAGE: u64 = 64 * 1024 * 1024;
/// Longest header line looked at.
const MAX_HEADER: u64 = 4096;

/// Copy messages from `input` to `output` until either ends or the client
/// sends `exit`. What is not a JSON-RPC message is reported and dropped.
/// Returns whether `shutdown` was requested, as `exit` expects.
pub async fn relay(
    mut input: impl AsyncBufRead + Unpin,
    mut output: impl AsyncWrite + Unpin,
) -> std::io::Result<bool> {
    let mut shutdown = false;
    while let Some(length) = read_header(&mut input).await? {
        if length > MAX_MESSAGE {
            eprintln!("m68k-lsp: skipped a message of {length} bytes");
            tokio::io::copy(&mut (&mut input).take(length), &mut tokio::io::sink()).await?;
            continue;
        }
        let mut body = Vec::new();
        (&mut input).take(length).read_to_end(&mut body).await?;
        if (body.len() as u64) < length {
            break;
        }
        let Some(method) = message_method(&body) else {
            eprintln!("m68k-lsp: ignored {length} bytes that are not a JSON-RPC message");
            continue;
        };
        output
            .write_all(format!("Content-Length: {length}\r\n\r\n").as_bytes())
            .await?;
        output.write_all(&body).await?;
        output.flush().await?;
        match method.as_deref() {
            Some("shutdown") => shutdown = true,
            Some("exit") => break,
            _ => {}
        }
    }
    Ok(shutdown)
}

/// The length the next header block announces; `None` at the end of input.
/// Lines that are no header are skipped, so reading finds its way back after
/// a broken frame.
async fn read_header(input: &mut (impl AsyncBufRead + Unpin)) -> std::io::Result<Option<u64>> {
    let mut length = None;
    loop {
        let mut line = Vec::new();
        let limited = &mut AsyncReadExt::take(&mut *input, MAX_HEADER);
        if limited.read_until(b'\n', &mut line).await? == 0 {
            return Ok(None);
        }
        let line = String::from_utf8_lossy(&line).to_ascii_lowercase();
        // The body of a frame without a length may precede it on the line.
        if let Some((_, value)) = line.rsplit_once("content-length:") {
            length = value.trim().parse().ok();
        } else if line.trim().is_empty()
            && let Some(length) = length
        {
            return Ok(Some(length));
        }
    }
}

/// The method of a request or notification, `Some(None)` for a response, and
/// `None` for anything else.
fn message_method(body: &[u8]) -> Option<Option<String>> {
    let message: serde_json::Value = serde_json::from_slice(body).ok()?;
    let message = message.as_object()?;
    if let Some(method) = message.get("method") {
        return Some(Some(method.as_str()?.to_string()));
    }
    let is_response = message.contains_key("result") || message.contains_key("error");
    (is_response && message.contains_key("id")).then_some(None)
}

/// Run [`relay`] in the background: the reader to serve from, and the task.
pub fn filtered(
    input: impl AsyncRead + Send + Unpin + 'static,
) -> (
    impl AsyncRead + Unpin,
    tokio::task::JoinHandle<std::io::Result<bool>>,
) {
    let (reader, writer) = tokio::io::duplex(64 * 1024);
    let task = tokio::spawn(relay(tokio::io::BufReader::new(input), writer));
    (reader, task)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(body: &str) -> String {
        format!("Content-Length: {}\r\n\r\n{body}", body.len())
    }

    #[tokio::test]
    async fn broken_frames_are_skipped() {
        let ping = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
        let reply = r#"{"jsonrpc":"2.0","id":7,"result":null}"#;
        let shutdown = r#"{"jsonrpc":"2.0","id":2,"method":"shutdown"}"#;
        let exit = r#"{"jsonrpc":"2.0","method":"exit"}"#;
        let mut input = String::new();
        for broken in ["not json", "{}", "[]", "null", r#"{"method":1}"#] {
            input += &frame(broken);
        }
        input += "\r\nContent-Length: many\r\n\r\n{}";
        input += "Content-Type: x\r\n\r\n{}";
        input += &frame(ping).to_lowercase();
        input += &format!("Content-Length: {}\r\n\r\n", 0);
        input += &(frame(reply) + &frame(shutdown) + &frame(exit) + &frame(ping));
        let mut output = Vec::new();
        assert!(relay(input.as_bytes(), &mut output).await.unwrap());
        let expected = frame(ping) + &frame(reply) + &frame(shutdown) + &frame(exit);
        assert_eq!(String::from_utf8(output).unwrap(), expected);
    }

    #[tokio::test]
    async fn end_of_input_ends_the_relay() {
        let cut = "Content-Length: 50\r\n\r\n{";
        assert!(!relay(cut.as_bytes(), Vec::new()).await.unwrap());
    }
}
