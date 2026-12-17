mod renderer;
mod source;

use crate::post::create::{check_post_community, publish_post};
use activitypub_federation::config::Data;
use actix_web::web::{Json, Path, Query};
use chrono::{DateTime, Utc};
use diesel::{
  OptionalExtension,
  QueryableByName,
  sql_query,
  sql_types::{Array, BigInt, Bool, Integer, Nullable, Text, Timestamptz},
};
use diesel_async::RunQueryDsl;
use lemmy_api_utils::{context::LemmyContext, utils::check_nsfw_allowed};
use lemmy_db_schema::source::community_tag::CommunityTag;
use lemmy_db_schema_file::newtypes::{CommunityId, CommunityTagId, LocalUserId, PostId};
use lemmy_db_views_local_user::LocalUserView;
use lemmy_db_views_post::api::CreatePost;
use lemmy_db_views_site::{SiteView, api::SuccessResponse};
use lemmy_diesel_utils::connection::{DbPool, get_conn};
use lemmy_utils::error::{LemmyErrorType, LemmyResult};
use serde::{Deserialize, Serialize};
use source::{FetchedSession, ImportProblem};
use std::time::Duration;
use tracing::warn;

#[derive(Deserialize)]
pub struct QueueSessionImport {
  request_key: String,
  source_url: String,
  model_id: String,
  community_id: CommunityId,
  nsfw: bool,
  tag_ids: Vec<CommunityTagId>,
}

#[derive(QueryableByName, Serialize)]
pub struct SessionImportStatus {
  #[diesel(sql_type = Integer)]
  id: i32,
  #[diesel(sql_type = Text)]
  status: String,
  #[diesel(sql_type = Nullable<Integer>)]
  post_id: Option<PostId>,
  #[diesel(sql_type = Nullable<Text>)]
  error: Option<String>,
}

const HISTORY_PAGE_SIZE: i64 = 20;

#[derive(Deserialize, Default)]
pub struct SessionImportHistoryQuery {
  before_id: Option<i32>,
}

#[derive(QueryableByName, Serialize)]
struct SessionImportHistoryItem {
  #[diesel(embed)]
  #[serde(flatten)]
  job: SessionImportStatus,
  #[diesel(sql_type = Text)]
  source_url: String,
  #[diesel(sql_type = Nullable<Timestamptz>)]
  submitted_at: Option<DateTime<Utc>>,
  #[diesel(sql_type = Integer)]
  attempts: i32,
}

#[derive(Serialize)]
pub struct SessionImportHistory {
  items: Vec<SessionImportHistoryItem>,
  next_before_id: Option<i32>,
}

#[derive(QueryableByName)]
struct Job {
  #[diesel(sql_type = Integer)]
  id: i32,
  #[diesel(sql_type = Integer)]
  requester_id: LocalUserId,
  #[diesel(sql_type = Integer)]
  community_id: CommunityId,
  #[diesel(sql_type = Text)]
  source_url: String,
  #[diesel(sql_type = Text)]
  model_id: String,
  #[diesel(sql_type = Bool)]
  nsfw: bool,
  #[diesel(sql_type = Array<Integer>)]
  tag_ids: Vec<CommunityTagId>,
  #[diesel(sql_type = Integer)]
  attempts: i32,
  #[diesel(sql_type = Integer)]
  attempt_limit: i32,
}

#[derive(Clone, Copy)]
pub(crate) struct SessionClaim {
  id: i32,
  attempt: i32,
}

pub async fn enqueue(
  Json(mut data): Json<QueueSessionImport>,
  context: Data<LemmyContext>,
  user: LocalUserView,
) -> LemmyResult<Json<SessionImportStatus>> {
  let url = source::share_url(&data.source_url).ok_or(LemmyErrorType::InvalidUrl)?;
  model_label(&data.model_id).ok_or(LemmyErrorType::InvalidPostAuthor)?;
  if data.request_key.len() != 36
    || !data
      .request_key
      .bytes()
      .all(|c| c.is_ascii_hexdigit() || c == b'-')
    || data.tag_ids.len() > 100
  {
    return Err(LemmyErrorType::InvalidName.into());
  }
  data.tag_ids.sort_unstable_by_key(|tag| tag.0);
  data.tag_ids.dedup();
  check_post_community(&context, &user, data.community_id).await?;
  let local_site = SiteView::read_local(&mut context.pool()).await?.local_site;
  check_nsfw_allowed(Some(data.nsfw), Some(&local_site))?;
  validate_session_tags(&mut context.pool(), data.community_id, &data.tag_ids).await?;

  let pool = &mut context.pool();
  let conn = &mut get_conn(pool).await?;
  let row = sql_query(
    "INSERT INTO session_import (requester_id, community_id, request_key, source_url, model_id, nsfw, tag_ids)
     VALUES ($1, $2, $3, $4, $5, $6, $7)
     ON CONFLICT (requester_id, request_key) DO UPDATE SET request_key = EXCLUDED.request_key
       WHERE (session_import.community_id, session_import.source_url, session_import.model_id,
              session_import.nsfw, session_import.tag_ids) =
             (EXCLUDED.community_id, EXCLUDED.source_url, EXCLUDED.model_id, EXCLUDED.nsfw, EXCLUDED.tag_ids)
     RETURNING id, status, post_id, error",
  )
  .bind::<Integer, _>(user.local_user.id)
  .bind::<Integer, _>(data.community_id)
  .bind::<Text, _>(data.request_key)
  .bind::<Text, _>(url.as_str())
  .bind::<Text, _>(data.model_id)
  .bind::<Bool, _>(data.nsfw)
  .bind::<Array<Integer>, _>(data.tag_ids)
  .get_result(conn)
  .await?;
  Ok(Json(row))
}

pub async fn status(
  id: Path<i32>,
  context: Data<LemmyContext>,
  user: LocalUserView,
) -> LemmyResult<Json<SessionImportStatus>> {
  let pool = &mut context.pool();
  let conn = &mut get_conn(pool).await?;
  let result = sql_query(
    "SELECT id, status, post_id, error FROM session_import WHERE id = $1 AND requester_id = $2",
  )
  .bind::<Integer, _>(id.into_inner())
  .bind::<Integer, _>(user.local_user.id)
  .get_result(conn)
  .await?;
  Ok(Json(result))
}

#[derive(Deserialize)]
pub struct RetrySessionImport {
  attempts: i32,
}

pub async fn retry(
  id: Path<i32>,
  Json(data): Json<RetrySessionImport>,
  context: Data<LemmyContext>,
  user: LocalUserView,
) -> LemmyResult<Json<SessionImportStatus>> {
  let result = {
    let pool = &mut context.pool();
    let conn = &mut get_conn(pool).await?;
    // Keep attempts increasing so an expired worker cannot publish against a new lease.
    sql_query(
      "UPDATE session_import
       SET status = 'queued', available_at = now(), lease_until = NULL,
           error = NULL, attempt_limit = attempts + 3
       WHERE id = $1 AND requester_id = $2 AND attempts = $3
         AND status IN ('failed', 'needs_review') AND post_id IS NULL
       RETURNING id, status, post_id, error",
    )
    .bind::<Integer, _>(*id)
    .bind::<Integer, _>(user.local_user.id)
    .bind::<Integer, _>(data.attempts)
    .get_result(conn)
    .await
    .optional()?
  };
  match result {
    Some(job) => Ok(Json(job)),
    None => status(id, context, user).await,
  }
}

pub async fn remove(
  id: Path<i32>,
  context: Data<LemmyContext>,
  user: LocalUserView,
) -> LemmyResult<Json<SuccessResponse>> {
  let pool = &mut context.pool();
  let conn = &mut get_conn(pool).await?;
  let removed = sql_query(
    "DELETE FROM session_import WHERE id = $1 AND requester_id = $2
       AND status IN ('failed', 'needs_review') AND post_id IS NULL",
  )
  .bind::<Integer, _>(id.into_inner())
  .bind::<Integer, _>(user.local_user.id)
  .execute(conn)
  .await?;
  if removed == 0 {
    return Err(LemmyErrorType::NotFound.into());
  }
  Ok(Json(SuccessResponse::default()))
}

pub async fn list_history(
  Query(query): Query<SessionImportHistoryQuery>,
  context: Data<LemmyContext>,
  user: LocalUserView,
) -> LemmyResult<Json<SessionImportHistory>> {
  let pool = &mut context.pool();
  let conn = &mut get_conn(pool).await?;
  let mut items = sql_query(
    "SELECT id, source_url, submitted_at, status, post_id, error, attempts
     FROM session_import WHERE requester_id = $1 AND ($2 IS NULL OR id < $2)
     ORDER BY id DESC LIMIT $3",
  )
  .bind::<Integer, _>(user.local_user.id)
  .bind::<Nullable<Integer>, _>(query.before_id)
  .bind::<BigInt, _>(HISTORY_PAGE_SIZE + 1)
  .load::<SessionImportHistoryItem>(conn)
  .await?;
  let next_before_id = if i64::try_from(items.len())? > HISTORY_PAGE_SIZE {
    items.pop();
    items.last().map(|item| item.job.id)
  } else {
    None
  };
  Ok(Json(SessionImportHistory {
    items,
    next_before_id,
  }))
}

pub(crate) async fn validate_session_tags(
  pool: &mut DbPool<'_>,
  community_id: CommunityId,
  tags: &[CommunityTagId],
) -> LemmyResult<()> {
  if !tags.is_empty() {
    let available = CommunityTag::read_for_community(pool, community_id).await?;
    if tags
      .iter()
      .any(|id| !available.iter().any(|tag| tag.id == *id))
    {
      return Err(LemmyErrorType::TagNotInCommunity.into());
    }
  }
  Ok(())
}

pub(crate) async fn record_publication(
  pool: &mut DbPool<'_>,
  claim: SessionClaim,
  post_id: PostId,
) -> LemmyResult<()> {
  let conn = &mut get_conn(pool).await?;
  let updated = sql_query(
    "UPDATE session_import SET status = 'published', post_id = $1, lease_until = NULL, error = NULL
     WHERE id = $2 AND attempts = $3 AND status = 'processing' AND lease_until > now()",
  )
  .bind::<Integer, _>(post_id)
  .bind::<Integer, _>(claim.id)
  .bind::<Integer, _>(claim.attempt)
  .execute(conn)
  .await?;
  if updated != 1 {
    return Err(LemmyErrorType::CouldntUpdate.into());
  }
  Ok(())
}

/// The zhifou.io Lemmy fork processes one import at a time per worker.
pub async fn run(context: Data<LemmyContext>) -> LemmyResult<()> {
  let client = source::client()?;
  let renderer = renderer::renderer_client()?;
  let mut timer = tokio::time::interval(Duration::from_secs(15));
  timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
  loop {
    timer.tick().await;
    if let Err(err) = process_next(&client, renderer.as_ref(), &context).await {
      warn!(error = %err.error_type, "Could not update session import queue");
    }
  }
}

async fn claim_next(context: &LemmyContext) -> LemmyResult<Option<Job>> {
  let pool = &mut context.pool();
  let conn = &mut get_conn(pool).await?;
  sql_query(
    "UPDATE session_import SET status = 'failed', lease_until = NULL, error = 'The import worker timed out.'
     WHERE status = 'processing' AND lease_until <= now() AND attempts >= attempt_limit",
  )
  .execute(conn)
  .await?;
  let job = sql_query(
    "WITH next AS (
       SELECT id FROM session_import WHERE attempts < attempt_limit AND available_at <= now()
          AND (status = 'queued' OR (status = 'processing' AND lease_until <= now()))
       ORDER BY available_at, id LIMIT 1 FOR UPDATE SKIP LOCKED
     )
     UPDATE session_import AS job SET status = 'processing', attempts = attempts + 1,
       lease_until = now() + interval '5 minutes', error = NULL
     FROM next WHERE job.id = next.id
     RETURNING job.id, requester_id, community_id, source_url, model_id, nsfw, tag_ids,
               attempts, attempt_limit",
  )
  .get_result(conn)
  .await
  .optional()?;
  Ok(job)
}

async fn process_next(
  client: &reqwest::Client,
  renderer: Option<&reqwest::Client>,
  context: &Data<LemmyContext>,
) -> LemmyResult<()> {
  let Some(job) = claim_next(context).await? else {
    return Ok(());
  };
  let mut aliases = Vec::new();
  let result = import_post(client, renderer, context, &job, &mut aliases).await;
  if result.is_err()
    && !aliases.is_empty()
    && matches!(has_published(context, &job).await, Ok(false))
  {
    renderer::remove_unpublished_figures(aliases, context).await;
  }
  let (status, reason) = match result {
    Ok(()) => return Ok(()),
    Err(ImportProblem::Retry) if job.attempts < job.attempt_limit => {
      ("queued", "ChatGPT is temporarily unavailable.")
    }
    Err(ImportProblem::Retry) => (
      "failed",
      "ChatGPT is temporarily unavailable. Submit the link again to retry.",
    ),
    Err(ImportProblem::Failed(reason)) => ("failed", reason),
    Err(ImportProblem::NeedsReview(reason)) => ("needs_review", reason),
  };
  let pool = &mut context.pool();
  let conn = &mut get_conn(pool).await?;
  sql_query(
    "UPDATE session_import SET status = $1, error = $2, lease_until = NULL,
       available_at = now() + (attempts - attempt_limit + 3) * interval '30 seconds'
     WHERE id = $3 AND attempts = $4 AND status = 'processing'",
  )
  .bind::<Text, _>(status)
  .bind::<Text, _>(reason)
  .bind::<Integer, _>(job.id)
  .bind::<Integer, _>(job.attempts)
  .execute(conn)
  .await?;
  Ok(())
}

async fn has_published(context: &LemmyContext, job: &Job) -> LemmyResult<bool> {
  #[derive(QueryableByName)]
  struct HasPublished {
    #[diesel(sql_type = Bool)]
    published: bool,
  }
  let pool = &mut context.pool();
  let conn = &mut get_conn(pool).await?;
  let row: HasPublished = sql_query(
    "SELECT EXISTS (SELECT 1 FROM session_import
      WHERE id = $1 AND attempts = $2 AND status = 'published') AS published",
  )
  .bind::<Integer, _>(job.id)
  .bind::<Integer, _>(job.attempts)
  .get_result(conn)
  .await?;
  Ok(row.published)
}

async fn import_post(
  client: &reqwest::Client,
  renderer: Option<&reqwest::Client>,
  context: &Data<LemmyContext>,
  job: &Job,
  aliases: &mut Vec<String>,
) -> Result<(), ImportProblem> {
  let user = LocalUserView::read(&mut context.pool(), job.requester_id)
    .await
    .map_err(|_| ImportProblem::Failed("The original posting account is unavailable."))?;
  check_post_community(context, &user, job.community_id)
    .await
    .map_err(|_| {
      ImportProblem::Failed("You no longer have permission to post in the selected community.")
    })?;
  validate_session_tags(&mut context.pool(), job.community_id, &job.tag_ids)
    .await
    .map_err(|_| {
      ImportProblem::NeedsReview("One or more community tags are no longer available.")
    })?;
  let session = match source::fetch(client, &job.source_url).await? {
    FetchedSession::Markdown(session) => session,
    FetchedSession::Rich { message_id } => {
      renderer::restore_figures(
        renderer,
        &job.source_url,
        &message_id,
        user.person.id,
        context,
        aliases,
      )
      .await?
    }
  };
  let data = CreatePost {
    community_id: job.community_id,
    author_name: model_label(&job.model_id).map(str::to_owned),
    name: session.title,
    body: Some(session.body),
    nsfw: Some(job.nsfw),
    tags: Some(job.tag_ids.clone()),
    ..Default::default()
  };
  let claim = SessionClaim {
    id: job.id,
    attempt: job.attempts,
  };
  publish_post(data, context.clone(), user, Some(claim))
    .await
    .map_err(|err| {
      warn!(job_id = job.id, error = %err.error_type, "Session import publication did not finish");
      ImportProblem::NeedsReview("The post did not pass publication checks.")
    })?;
  Ok(())
}

fn model_label(id: &str) -> Option<&'static str> {
  Some(match id {
    "gpt-6.3-astra" => "GPT-6.3 Astra",
    "gpt-6.2-astra" => "GPT-6.2 Astra",
    "gpt-6.2-sol" => "GPT-6.2 Sol",
    "gpt-6.1-sol" => "GPT-6.1 Sol",
    "gpt-6" => "GPT-6",
    "gpt-5.6-sol" => "GPT-5.6 Sol",
    "gpt-5.5" => "GPT-5.5",
    "gpt-5.4" => "GPT-5.4",
    "chatgpt-unknown" => "ChatGPT (model unknown)",
    _ => return None,
  })
}

#[cfg(test)]
mod tests {
  use super::*;
  use lemmy_db_schema::{
    source::{
      community::{Community, CommunityInsertForm},
      community_tag::CommunityTagInsertForm,
      instance::Instance,
      local_site::LocalSite,
    },
    test_data::TestData,
  };
  use lemmy_diesel_utils::traits::Crud;
  use serial_test::serial;

  #[tokio::test]
  #[serial]
  async fn session_import_publishes_once_and_keeps_tags() -> LemmyResult<()> {
    let context = LemmyContext::init_test_context().await;
    let pool = &mut context.pool();
    let fixture = TestData::create(pool).await?;
    let admin = LocalUserView::create_test_user(pool, "session_import_admin", "", true).await?;
    let community = Community::create(
      pool,
      &CommunityInsertForm::new(
        fixture.instance.id,
        "session_import_test".into(),
        "pubkey".into(),
      ),
    )
    .await?;
    let tag = CommunityTag::create(
      pool,
      &CommunityTagInsertForm {
        community_id: community.id,
        ap_id: url::Url::parse("https://example.org/c/session_import_test/tag/sample")?.into(),
        name: "sample".into(),
        display_name: None,
        deleted: Some(false),
        summary: None,
        color: None,
      },
    )
    .await?;
    let body = "#### A section\n\nThe shared result. [Source](https://example.com/path/123?utm_content=chatgpt&id=123)";
    let enqueue_data = || {
      Json(QueueSessionImport {
        request_key: "0e5dc25d-84e7-40f3-a91a-583f6faecdce".into(),
        source_url: "https://chatgpt.com/s/session_import_test".into(),
        model_id: "gpt-6.2-sol".into(),
        community_id: community.id,
        nsfw: true,
        tag_ids: vec![tag.id],
      })
    };
    let queued = enqueue(enqueue_data(), context.clone(), admin.clone()).await?;
    let duplicate = enqueue(enqueue_data(), context.clone(), admin.clone()).await?;
    assert_eq!(queued.id, duplicate.id);
    let job = claim_next(&context)
      .await?
      .ok_or(LemmyErrorType::NotFound)?;
    assert_eq!(job.id, queued.id);
    assert!(claim_next(&context).await?.is_none());
    let other_admin = LocalUserView::create_test_user(pool, "session_lurker", "", true).await?;
    {
      let conn = &mut get_conn(pool).await?;
      sql_query("UPDATE session_import SET status = 'needs_review', error = 'Review fixture', lease_until = NULL WHERE id = $1")
        .bind::<Integer, _>(job.id)
        .execute(conn)
        .await?;
    }
    let retry_data = || {
      Json(RetrySessionImport {
        attempts: job.attempts,
      })
    };
    let private_retry = retry(
      Path::from(job.id),
      retry_data(),
      context.clone(),
      other_admin.clone(),
    )
    .await;
    assert!(matches!(private_retry, Err(err) if err.error_type == LemmyErrorType::NotFound));
    for _ in 0..2 {
      let queued_again = retry(
        Path::from(job.id),
        retry_data(),
        context.clone(),
        admin.clone(),
      )
      .await?;
      assert_eq!(queued_again.status, "queued");
      assert_eq!(queued_again.id, job.id);
      assert!(queued_again.error.is_none());
    }
    let retried = claim_next(&context)
      .await?
      .ok_or(LemmyErrorType::NotFound)?;
    assert_eq!(retried.id, job.id);
    assert_eq!(retried.attempts, job.attempts + 1);
    assert_eq!(retried.attempt_limit, job.attempts + 3);
    assert_eq!(retried.source_url, job.source_url);
    assert_eq!(retried.model_id, job.model_id);
    assert_eq!(retried.community_id, job.community_id);
    assert_eq!(retried.nsfw, job.nsfw);
    assert_eq!(retried.tag_ids, job.tag_ids);
    let post_data = || CreatePost {
      name: "Plain share fixture".into(),
      author_name: model_label(&job.model_id).map(str::to_owned),
      body: Some(body.to_owned()),
      community_id: community.id,
      nsfw: Some(job.nsfw),
      tags: Some(job.tag_ids.clone()),
      ..Default::default()
    };
    let claim = SessionClaim {
      id: retried.id,
      attempt: retried.attempts,
    };
    let published = publish_post(post_data(), context.clone(), admin.clone(), Some(claim)).await?;
    assert_eq!(
      published.post_view.post.author_name.as_deref(),
      Some("GPT-6.2 Sol")
    );
    assert_eq!(
      published.post_view.post.body.as_deref(),
      Some("#### A section\n\nThe shared result. [Source](https://example.com/path/123?id=123)")
    );
    assert!(published.post_view.post.nsfw);
    assert_eq!(
      published
        .post_view
        .tags
        .0
        .iter()
        .map(|tag| tag.id)
        .collect::<Vec<_>>(),
      vec![tag.id]
    );
    let job_status = status(Path::from(queued.id), context.clone(), admin.clone()).await?;
    assert_eq!(job_status.status, "published");
    assert_eq!(job_status.post_id, Some(published.post_view.post.id));
    let second = publish_post(post_data(), context.clone(), admin.clone(), Some(claim)).await;
    assert!(second.is_err());

    let published_retry = retry(
      Path::from(job.id),
      retry_data(),
      context.clone(),
      admin.clone(),
    )
    .await?;
    assert_eq!(published_retry.status, "published");
    let protected = remove(Path::from(job.id), context.clone(), admin.clone()).await;
    assert!(matches!(protected, Err(err) if err.error_type == LemmyErrorType::NotFound));
    let mut removable = enqueue_data();
    removable.request_key = "6a5dc25d-84e7-40f3-a91a-583f6faecdce".into();
    let removable = enqueue(removable, context.clone(), admin.clone()).await?;
    let active_remove = remove(Path::from(removable.id), context.clone(), admin.clone()).await;
    assert!(matches!(active_remove, Err(err) if err.error_type == LemmyErrorType::NotFound));
    {
      let conn = &mut get_conn(pool).await?;
      sql_query("UPDATE session_import SET status = 'failed' WHERE id = $1")
        .bind::<Integer, _>(removable.id)
        .execute(conn)
        .await?;
    }
    let private_remove = remove(
      Path::from(removable.id),
      context.clone(),
      other_admin.clone(),
    )
    .await;
    assert!(matches!(private_remove, Err(err) if err.error_type == LemmyErrorType::NotFound));
    assert!(
      remove(Path::from(removable.id), context.clone(), admin.clone())
        .await?
        .success
    );
    let removed_status = status(Path::from(removable.id), context.clone(), admin.clone()).await;
    assert!(matches!(removed_status, Err(err) if err.error_type == LemmyErrorType::NotFound));
    let inaccessible = status(Path::from(queued.id), context.clone(), other_admin.clone()).await;
    assert!(matches!(inaccessible, Err(err) if err.error_type == LemmyErrorType::NotFound));
    let private_history = list_history(
      Query(SessionImportHistoryQuery::default()),
      context.clone(),
      other_admin,
    )
    .await?;
    assert!(private_history.items.is_empty());
    let history = list_history(
      Query(SessionImportHistoryQuery::default()),
      context.clone(),
      admin.clone(),
    )
    .await?;
    let stored = history
      .items
      .as_slice()
      .first()
      .ok_or(LemmyErrorType::NotFound)?;
    assert_eq!(
      stored.source_url,
      "https://chatgpt.com/s/session_import_test"
    );
    assert!(stored.submitted_at.is_some());
    assert_eq!(stored.job.status, "published");
    assert_eq!(stored.job.post_id, job_status.post_id);
    assert_eq!(history.items.len(), 1);
    let older_history = list_history(
      Query(SessionImportHistoryQuery {
        before_id: Some(queued.id),
      }),
      context.clone(),
      admin.clone(),
    )
    .await?;
    assert!(older_history.items.is_empty());
    let conn = &mut get_conn(pool).await?;
    #[derive(QueryableByName)]
    struct Count {
      #[diesel(sql_type = diesel::sql_types::BigInt)]
      count: i64,
    }
    let posts: Count = sql_query("SELECT count(*) AS count FROM post WHERE community_id = $1")
      .bind::<Integer, _>(community.id)
      .get_result(conn)
      .await?;
    assert_eq!(posts.count, 1);
    LocalSite::delete(&mut context.pool()).await?;
    Instance::delete(&mut context.pool(), admin.person.instance_id).await?;
    fixture.delete(&mut context.pool()).await?;
    Ok(())
  }
}
