use super::source::{ImportProblem, ImportedSession};
use activitypub_federation::config::Data;
use base64::{Engine, engine::general_purpose::STANDARD};
use lemmy_api_utils::{
  context::LemmyContext,
  request::{PictrsResponse, delete_image_alias},
};
use lemmy_db_schema::source::images::{LocalImage, LocalImageForm};
use lemmy_db_schema_file::PersonId;
use lemmy_utils::error::{LemmyErrorType, LemmyResult};
use reqwest::{
  Client,
  StatusCode,
  multipart::{Form, Part},
  redirect::Policy,
};
use serde::Deserialize;
use std::{path::PathBuf, time::Duration};
use tracing::warn;
use url::Url;

const MAX_RENDER_BYTES: usize = 9_000_000;
const MAX_PNG_BYTES: usize = 1_000_000;
const MAX_FIGURES: usize = 16;

#[derive(Deserialize)]
struct RenderedSession {
  title: String,
  message_id: String,
  parts: Vec<RenderedPart>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum RenderedPart {
  Markdown { text: String },
  Image { alt: String, png: String },
}

pub(super) fn renderer_client() -> LemmyResult<Option<Client>> {
  #[cfg(unix)]
  if let Some(path) = std::env::var_os("LEMMY_SESSION_RENDERER_SOCKET") {
    let client = Client::builder()
      .unix_socket(PathBuf::from(path))
      .redirect(Policy::none())
      .connect_timeout(Duration::from_secs(5))
      .timeout(Duration::from_secs(90))
      .build()?;
    return Ok(Some(client));
  }
  Ok(None)
}

pub(super) async fn restore_figures(
  client: Option<&Client>,
  source_url: &str,
  message_id: &str,
  owner: PersonId,
  context: &Data<LemmyContext>,
  aliases: &mut Vec<String>,
) -> Result<ImportedSession, ImportProblem> {
  let Some(client) = client else {
    return Err(ImportProblem::NeedsReview(
      "The ChatGPT share contains rich components. The local session renderer is not configured.",
    ));
  };
  let mut response = client
    .post("http://session-renderer/render")
    .json(&serde_json::json!({ "url": source_url }))
    .send()
    .await
    .map_err(|_| ImportProblem::Retry)?;
  let status = response.status();
  if status.is_server_error() {
    return Err(ImportProblem::Retry);
  }
  if status == StatusCode::UNPROCESSABLE_ENTITY {
    return Err(ImportProblem::NeedsReview(
      "A visual component did not render or requires review.",
    ));
  }
  if !status.is_success() {
    return Err(ImportProblem::Failed(
      "The renderer rejected the share link.",
    ));
  }
  let mut bytes = Vec::new();
  while let Some(chunk) = response.chunk().await.map_err(|_| ImportProblem::Retry)? {
    if bytes.len().saturating_add(chunk.len()) > MAX_RENDER_BYTES {
      return Err(ImportProblem::NeedsReview(
        "The rendered share exceeds the import size limit.",
      ));
    }
    bytes.extend(chunk);
  }
  let render: RenderedSession = serde_json::from_slice(&bytes).map_err(|_| {
    ImportProblem::NeedsReview("The renderer did not return a complete transcript.")
  })?;
  if render.message_id != message_id {
    return Err(ImportProblem::NeedsReview(
      "The shared message changed while it was being imported.",
    ));
  }
  let figure_count = render
    .parts
    .iter()
    .filter(|part| matches!(part, RenderedPart::Image { .. }))
    .count();
  if figure_count == 0 || figure_count > MAX_FIGURES {
    return Err(ImportProblem::NeedsReview(
      "The renderer did not return the expected figures.",
    ));
  }
  let resize = lemmy_db_views_site::SiteView::read_local(&mut context.pool())
    .await
    .map_err(|_| ImportProblem::Retry)?
    .local_site
    .image_max_upload_size
    .to_string();

  let mut body = Vec::new();
  for part in render.parts {
    match part {
      RenderedPart::Markdown { text } => body.push(text),
      RenderedPart::Image { alt, png } => {
        let png = decode_png(&png)?;
        let url = upload_png(png, owner, &resize, context, aliases)
          .await
          .map_err(|err| {
            warn!(error = %err.error_type, "Could not store a rendered session figure");
            ImportProblem::Retry
          })?;
        let alt = alt
          .replace('\\', "\\\\")
          .replace('[', "\\[")
          .replace(']', "\\]");
        body.push(format!("![{alt}]({url})"));
      }
    }
  }
  let title = if (3..=200).contains(&render.title.trim().chars().count()) {
    render.title
  } else {
    "ChatGPT 会话".to_owned()
  };
  Ok(ImportedSession {
    title,
    body: body.join("\n\n"),
  })
}

fn decode_png(encoded: &str) -> Result<Vec<u8>, ImportProblem> {
  if encoded.len() > MAX_PNG_BYTES.div_ceil(3) * 4 {
    return Err(ImportProblem::NeedsReview(
      "A rendered figure exceeds the image size limit.",
    ));
  }
  let bytes = STANDARD
    .decode(encoded)
    .map_err(|_| ImportProblem::NeedsReview("The renderer returned an invalid image."))?;
  if bytes.len() > MAX_PNG_BYTES || !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
    return Err(ImportProblem::NeedsReview(
      "The renderer returned an invalid PNG.",
    ));
  }
  Ok(bytes)
}

async fn upload_png(
  bytes: Vec<u8>,
  owner: PersonId,
  resize: &str,
  context: &Data<LemmyContext>,
  aliases: &mut Vec<String>,
) -> LemmyResult<Url> {
  let endpoint = context.settings().pictrs()?.url.join("image")?;
  let part = Part::bytes(bytes)
    .file_name("session.png")
    .mime_str("image/png")?;
  let request = Client::new()
    .post(endpoint)
    .timeout(Duration::from_secs(8))
    .query(&[
      ("allow_video", "false"),
      ("allow_animation", "false"),
      ("resize", resize),
    ])
    .multipart(Form::new().part("images[]", part))
    .build()?;
  let images = context
    .pictrs_client()
    .execute(request)
    .await?
    .error_for_status()?
    .json::<PictrsResponse>()
    .await?;
  let mut files = images.files.into_iter();
  let file = files
    .next()
    .ok_or(LemmyErrorType::PictrsInvalidImageUpload(images.msg))?;
  aliases.push(file.file.clone());
  let url = file.image_url(&context.settings().get_protocol_and_hostname())?;
  let form = LocalImageForm {
    pictrs_alias: file.file,
    person_id: owner,
    thumbnail_for_post_id: None,
  };
  LocalImage::create(
    &mut context.pool(),
    &form,
    &file.details.build_image_details_form(&url),
  )
  .await?;
  Ok(url)
}

pub(super) async fn remove_unpublished_figures(aliases: Vec<String>, context: &LemmyContext) {
  for alias in aliases {
    if let Err(err) = delete_image_alias(&alias, context).await {
      warn!(error = %err.error_type, "Could not remove media for an unpublished session import");
    }
  }
}
