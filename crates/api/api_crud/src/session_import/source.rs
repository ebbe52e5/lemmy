use reqwest::{Client, StatusCode, redirect::Policy};
use serde::Deserialize;
use std::time::Duration;
use url::Url;

const MAX_SHARE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub enum ImportProblem {
  Retry,
  Failed(&'static str),
  NeedsReview(&'static str),
}

#[derive(Debug)]
pub struct ImportedSession {
  pub title: String,
  pub body: String,
}

#[derive(Debug)]
pub enum FetchedSession {
  Markdown(ImportedSession),
  Rich { message_id: String },
}

pub fn share_url(input: &str) -> Option<Url> {
  let mut url = Url::parse(input.trim()).ok()?;
  if url.scheme() != "https"
    || url.host_str()? != "chatgpt.com"
    || url.port().is_some()
    || !url.username().is_empty()
    || url.password().is_some()
  {
    return None;
  }
  let mut parts = url.path().trim_end_matches('/').split('/');
  let (Some(""), Some("share" | "s"), Some(id), None) =
    (parts.next(), parts.next(), parts.next(), parts.next())
  else {
    return None;
  };
  if id.is_empty()
    || id.len() > 128
    || !id
      .bytes()
      .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
  {
    return None;
  }
  let path = url.path().trim_end_matches('/').to_owned();
  url.set_path(&path);
  url.set_query(None);
  url.set_fragment(None);
  Some(url)
}

pub fn client() -> Result<Client, reqwest::Error> {
  Client::builder()
    .redirect(Policy::none())
    .connect_timeout(Duration::from_secs(10))
    .timeout(Duration::from_secs(30))
    .user_agent("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36")
    .build()
}

pub async fn fetch(client: &Client, url: &str) -> Result<FetchedSession, ImportProblem> {
  let Some(url) = share_url(url) else {
    return Err(ImportProblem::Failed("Invalid ChatGPT share URL."));
  };
  let mut response = client
    .get(url)
    .header("Accept", "text/html")
    .send()
    .await
    .map_err(|_| ImportProblem::Retry)?;
  let status = response.status();
  if status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS {
    return Err(ImportProblem::Retry);
  }
  if !status.is_success() {
    return Err(ImportProblem::Failed(
      "The ChatGPT share link could not be opened publicly.",
    ));
  }
  let mut bytes = Vec::new();
  while let Some(chunk) = response.chunk().await.map_err(|_| ImportProblem::Retry)? {
    if bytes.len().saturating_add(chunk.len()) > MAX_SHARE_BYTES {
      return Err(ImportProblem::NeedsReview(
        "The shared page is too large to import automatically.",
      ));
    }
    bytes.extend(chunk);
  }
  let html = std::str::from_utf8(&bytes)
    .map_err(|_| ImportProblem::Failed("The shared page is not UTF-8."))?;
  extract(html)
}

#[derive(Deserialize)]
struct SharePage {
  conversation: Conversation,
}

#[derive(Deserialize)]
struct Conversation {
  title: Option<String>,
  messages: Vec<Message>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Message {
  id: Option<String>,
  role: String,
  content: String,
  source: Option<MessageSource>,
  rendered_html: Option<String>,
}

#[derive(Deserialize)]
struct MessageSource {
  markdown: Option<String>,
  dil: Option<serde_json::Value>,
}

fn extract(html: &str) -> Result<FetchedSession, ImportProblem> {
  let Some((_, tail)) = html.split_once("id=\"__WEB_MOBILE_DATA__\"") else {
    return Err(ImportProblem::NeedsReview(
      "This ChatGPT share-page format is not supported yet.",
    ));
  };
  let json = tail
    .split_once('>')
    .and_then(|(_, tail)| tail.split_once("</script>"))
    .map(|(json, _)| json)
    .ok_or(ImportProblem::Failed(
      "ChatGPT did not return a readable share snapshot.",
    ))?;
  let data: SharePage = serde_json::from_str(json).map_err(|_| {
    ImportProblem::NeedsReview("This ChatGPT snapshot format is not supported yet.")
  })?;
  let show_roles = data.conversation.messages.len() > 1;
  let mut blocks = Vec::new();
  for message in data.conversation.messages {
    if message
      .source
      .as_ref()
      .is_some_and(|source| source.dil.is_some())
    {
      return match message.id {
        Some(message_id) if !show_roles && message.role == "assistant" => {
          Ok(FetchedSession::Rich { message_id })
        }
        _ => Err(ImportProblem::NeedsReview(
          "This rich share format is not supported. A single assistant response is required.",
        )),
      };
    }
    let role = match message.role.as_str() {
      "user" => "用户",
      "assistant" => "ChatGPT",
      _ => {
        return Err(ImportProblem::NeedsReview(
          "The share contains an unsupported message type.",
        ));
      }
    };
    let markdown = message
      .source
      .and_then(|source| source.markdown)
      .filter(|markdown| !markdown.trim().is_empty())
      .unwrap_or(message.content);
    if markdown.trim().is_empty()
      || markdown.contains("![")
      || markdown.contains('<')
      || markdown
        .lines()
        .any(|line| line.trim_start().starts_with("```mermaid"))
      || message.rendered_html.as_deref().is_some_and(|html| {
        [
          "<img", "<svg", "<canvas", "<iframe", "<video", "<details", "<math",
        ]
        .iter()
        .any(|tag| html.contains(tag))
      })
    {
      return Err(ImportProblem::NeedsReview(
        "The share contains content that needs a rendering check.",
      ));
    }
    let markdown = map_headings(&markdown);
    blocks.push(if show_roles {
      format!("**{role}**\n\n{markdown}")
    } else {
      markdown
    });
  }
  if blocks.is_empty() {
    return Err(ImportProblem::Failed(
      "The shared snapshot contains no conversation messages.",
    ));
  }
  let body = blocks.join("\n\n---\n\n");
  if body.encode_utf16().count() > 50_000 {
    return Err(ImportProblem::NeedsReview(
      "The conversation exceeds the post body limit.",
    ));
  }
  let title = data
    .conversation
    .title
    .filter(|title| (3..=200).contains(&title.trim().chars().count()))
    .unwrap_or_else(|| "ChatGPT 会话".to_owned());
  Ok(FetchedSession::Markdown(ImportedSession { title, body }))
}

fn map_headings(markdown: &str) -> String {
  let mut fence = None;
  markdown
    .lines()
    .map(|line| {
      let trimmed = line.trim_start();
      let marker = trimmed.chars().next().filter(|c| matches!(c, '`' | '~'));
      let length = marker.map_or(0, |marker| {
        trimmed.chars().take_while(|c| *c == marker).count()
      });
      if let Some((current, size)) = fence {
        if marker == Some(current)
          && length >= size
          && trimmed.chars().skip(length).all(char::is_whitespace)
        {
          fence = None;
        }
        return line.to_owned();
      }
      if let Some(marker) = marker.filter(|_| length >= 3) {
        fence = Some((marker, length));
        return line.to_owned();
      }
      if line.starts_with("# ") || line.starts_with("## ") {
        return format!("###{line}");
      }
      line.to_owned()
    })
    .collect::<Vec<_>>()
    .join("\n")
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn extracts_ordered_markdown_and_flags_rich_snapshots() {
    let simple = r##"<script id="__WEB_MOBILE_DATA__" type="application/json">{"conversation":{"title":"Shared example","messages":[{"role":"user","content":"Question"},{"role":"assistant","content":"# Answer\n\n| A | B |\n|---|---|\n| 1 | 2 |"}]}}</script>"##;
    let result = match extract(simple) {
      Ok(FetchedSession::Markdown(session)) => Some(session),
      _ => None,
    };
    assert_eq!(
      result.as_ref().map(|session| session.title.as_str()),
      Some("Shared example")
    );
    assert_eq!(
      result.as_ref().map(|session| session.body.as_str()),
      Some(
        "**用户**\n\nQuestion\n\n---\n\n**ChatGPT**\n\n#### Answer\n\n| A | B |\n|---|---|\n| 1 | 2 |"
      )
    );
    let rich = r#"<script id="__WEB_MOBILE_DATA__">{"conversation":{"messages":[{"role":"assistant","id":"rich-message","content":"Fallback","source":{"dil":{"code":"diagram"}}}]}}</script>"#;
    assert!(matches!(
      extract(rich),
      Ok(FetchedSession::Rich { message_id }) if message_id == "rich-message"
    ));
  }

  #[test]
  fn validates_share_url_and_preserves_code() {
    assert_eq!(
      share_url("https://chatgpt.com/s/test?source=share").map(|url| url.to_string()),
      Some("https://chatgpt.com/s/test".to_owned())
    );
    assert!(share_url("https://chatgpt.com.example.org/share/test").is_none());
    assert!(share_url("https://chatgpt.com/c/test").is_none());
    assert_eq!(
      map_headings("# heading\n```sh\n# comment\n```\n## subheading"),
      "#### heading\n```sh\n# comment\n```\n##### subheading"
    );
  }
}
