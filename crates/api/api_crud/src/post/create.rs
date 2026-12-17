use super::convert_published_time;
use crate::{
  community_use_pending,
  session_import::{SessionClaim, record_publication, validate_session_tags},
};
use activitypub_federation::config::Data;
use actix_web::web::Json;
use diesel_async::scoped_futures::ScopedFutureExt;
use lemmy_api_utils::{
  build_response::build_post_response,
  context::LemmyContext,
  notify::NotifyData,
  plugins::{plugin_hook_after, plugin_hook_before},
  request::generate_post_link_metadata,
  send_activity::SendActivityData,
  utils::{
    check_community_user_action,
    check_nsfw_allowed,
    get_url_blocklist,
    honeypot_check,
    is_mod_or_admin,
    process_markdown_opt,
    send_webmention,
    slur_regex,
    update_post_tags,
  },
};
use lemmy_db_schema::{
  impls::actor_language::validate_post_language,
  source::{
    community_tag::PostCommunityTag,
    post::{Post, PostActions, PostInsertForm, PostLikeForm},
  },
  traits::Likeable,
};
use lemmy_db_schema_file::{enums::CommunityFollowerState, newtypes::CommunityId};
use lemmy_db_views_community::CommunityView;
use lemmy_db_views_community_moderator::CommunityModeratorView;
use lemmy_db_views_local_user::LocalUserView;
use lemmy_db_views_post::api::{CreatePost, PostResponse};
use lemmy_db_views_site::SiteView;
use lemmy_diesel_utils::{
  connection::{DbPool, get_conn},
  traits::Crud,
  utils::diesel_url_create,
};
use lemmy_utils::{
  error::{LemmyErrorType, LemmyResult},
  utils::{
    markdown::code_links::clean_urls_skip_code_links,
    slurs::check_slurs,
    validation::{
      is_url_blocked,
      is_valid_alt_text_field,
      is_valid_body_field,
      is_valid_post_author,
      is_valid_post_title,
      is_valid_url,
    },
  },
};

pub async fn create_post(
  Json(data): Json<CreatePost>,
  context: Data<LemmyContext>,
  local_user_view: LocalUserView,
) -> LemmyResult<Json<PostResponse>> {
  publish_post(data, context, local_user_view, None).await
}

pub(crate) async fn publish_post(
  data: CreatePost,
  context: Data<LemmyContext>,
  local_user_view: LocalUserView,
  session_claim: Option<SessionClaim>,
) -> LemmyResult<Json<PostResponse>> {
  honeypot_check(&data.honeypot)?;
  let local_site = SiteView::read_local(&mut context.pool()).await?.local_site;

  let slur_regex = slur_regex(&context).await?;
  check_slurs(&data.name, &slur_regex)?;
  let url_blocklist = get_url_blocklist(&context).await?;

  // The zhifou.io Lemmy fork allows standard tracking cleanup on imported links.
  let input_body = if session_claim.is_some() {
    data.body.as_deref().map(clean_urls_skip_code_links)
  } else {
    data.body
  };
  let body = process_markdown_opt(
    &input_body,
    &slur_regex,
    &url_blocklist,
    &local_site,
    &context,
  )
  .await?;
  if session_claim.is_some() && body != input_body {
    return Err(LemmyErrorType::InvalidBodyField.into());
  }
  let url = diesel_url_create(data.url.as_deref())?;
  let custom_thumbnail = diesel_url_create(data.custom_thumbnail.as_deref())?;
  check_nsfw_allowed(data.nsfw, Some(&local_site))?;

  is_valid_post_title(&data.name)?;
  let author_name = match data.author_name.as_deref().map(str::trim) {
    Some(author_name) => {
      is_valid_post_author(author_name)?;
      check_slurs(author_name, &slur_regex)?;
      author_name
    }
    None => local_user_view
      .person
      .display_name
      .as_deref()
      .map(str::trim)
      .filter(|name| !name.is_empty())
      .unwrap_or(&local_user_view.person.name),
  };

  if let Some(url) = &url {
    is_url_blocked(url, &url_blocklist)?;
    is_valid_url(url)?;
  }

  if let Some(custom_thumbnail) = &custom_thumbnail {
    is_valid_url(custom_thumbnail)?;
  }

  if let Some(alt_text) = &data.alt_text {
    is_valid_alt_text_field(alt_text)?;
  }

  if let Some(body) = &body {
    is_valid_body_field(body, true)?;
  }

  let community_view = check_post_community(&context, &local_user_view, data.community_id).await?;
  let community = &community_view.community;

  // Ensure that all posts in NSFW communities are marked as NSFW
  let nsfw = if community.nsfw {
    Some(true)
  } else {
    data.nsfw
  };

  let scheduled_publish_time_at =
    convert_published_time(data.scheduled_publish_time_at, &local_user_view, &context).await?;
  let mut post_form = PostInsertForm {
    url,
    body,
    author_name: Some(author_name.to_owned()),
    alt_text: data.alt_text.clone(),
    nsfw,
    language_id: data.language_id,
    federation_pending: Some(community_use_pending(community, &context).await),
    scheduled_publish_time_at,
    ..PostInsertForm::new(
      data.name.trim().to_string(),
      local_user_view.person.id,
      data.community_id,
    )
  };

  post_form = plugin_hook_before("local_post_before_create", post_form).await?;
  validate_post_language(
    &mut context.pool(),
    post_form.language_id,
    data.community_id,
  )
  .await?;

  let inserted_post = if let Some(claim) = session_claim {
    let tags = data.tags.as_deref().unwrap_or_default();
    get_conn(&mut context.pool())
      .await?
      .run_transaction(|conn| {
        async move {
          let pool = &mut DbPool::Conn(conn);
          validate_session_tags(pool, data.community_id, tags).await?;
          let post = Post::create(pool, &post_form).await?;
          if !tags.is_empty() {
            PostCommunityTag::update(pool, &post, tags).await?;
          }
          record_publication(pool, claim, post.id).await?;
          Ok(post)
        }
        .scope_boxed()
      })
      .await?
  } else {
    Post::create(&mut context.pool(), &post_form).await?
  };

  plugin_hook_after("local_post_after_create", &inserted_post);

  if session_claim.is_none()
    && let Some(tags) = &data.tags
  {
    update_post_tags(&inserted_post, tags, &context).await?;
  }

  let community_id = community.id;
  let federate_post = if scheduled_publish_time_at.is_none() {
    send_webmention(inserted_post.clone(), community, context.clone());
    |post| Some(SendActivityData::CreatePost(post))
  } else {
    |_| None
  };
  generate_post_link_metadata(
    inserted_post.clone(),
    custom_thumbnail.map(Into::into),
    federate_post,
    context.clone(),
  )
  .await?;

  // They like their own post by default
  let person_id = local_user_view.person.id;
  let post_id = inserted_post.id;
  let like_form = PostLikeForm::new(post_id, person_id, Some(true));

  PostActions::like(&mut context.pool(), &like_form).await?;

  NotifyData {
    do_send_email: !local_site.email_notifications_disabled,
    ..NotifyData::new(
      inserted_post.clone(),
      local_user_view.person.clone(),
      community.clone(),
    )
  }
  .send(&context);

  PostActions::mark_as_read(&mut context.pool(), person_id, &[post_id]).await?;

  build_post_response(&context, community_id, local_user_view, post_id).await
}

pub(crate) async fn check_post_community(
  context: &LemmyContext,
  local_user_view: &LocalUserView,
  community_id: CommunityId,
) -> LemmyResult<CommunityView> {
  let community_view = CommunityView::read(
    &mut context.pool(),
    community_id,
    Some(&local_user_view.local_user),
    false,
  )
  .await?;
  let community = &community_view.community;
  check_community_user_action(local_user_view, community, &mut context.pool()).await?;

  // zhifou.io Lemmy fork: only accepted followers, moderators and admins can post, in public
  // communities too.
  let is_member = community_view
    .community_actions
    .as_ref()
    .and_then(|a| a.follow_state)
    == Some(CommunityFollowerState::Accepted);
  if !is_member
    && is_mod_or_admin(&mut context.pool(), local_user_view, community.id)
      .await
      .is_err()
  {
    return Err(LemmyErrorType::MustJoinCommunityToPost.into());
  }

  if community.posting_restricted_to_mods {
    CommunityModeratorView::check_is_community_moderator(
      &mut context.pool(),
      community_id,
      local_user_view.local_user.person_id,
    )
    .await?;
  }

  Ok(community_view)
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::post::update::edit_post;
  use lemmy_db_schema::{
    source::{
      community::{
        Community,
        CommunityActions,
        CommunityFollowerForm,
        CommunityInsertForm,
        CommunityModeratorForm,
      },
      instance::Instance,
      local_site::LocalSite,
    },
    test_data::TestData,
    traits::Followable,
  };
  use lemmy_db_views_post::api::EditPost;
  use lemmy_utils::error::LemmyErrorType;
  use serial_test::serial;

  async fn post_as(
    context: &Data<LemmyContext>,
    community: &Community,
    user: &LocalUserView,
  ) -> LemmyResult<Json<PostResponse>> {
    create_post(
      Json(CreatePost {
        name: format!("Post by {}", user.person.name),
        community_id: community.id,
        ..Default::default()
      }),
      context.clone(),
      user.clone(),
    )
    .await
  }

  #[tokio::test]
  #[serial]
  async fn test_post_author_byline() -> LemmyResult<()> {
    let context = LemmyContext::init_test_context().await;
    let pool = &mut context.pool();
    let data = TestData::create(pool).await?;
    let admin = LocalUserView::create_test_user(pool, "byline_admin", "", true).await?;
    let community = Community::create(
      pool,
      &CommunityInsertForm::new(
        data.instance.id,
        "author_byline".to_owned(),
        "pubkey".to_owned(),
      ),
    )
    .await?;

    let default_post = post_as(&context, &community, &admin).await?;
    assert_eq!(
      default_post.post_view.post.author_name.as_deref(),
      Some(admin.person.name.as_str())
    );

    let create = |author_name: &str| {
      create_post(
        Json(CreatePost {
          name: "Byline example".to_owned(),
          author_name: Some(author_name.to_owned()),
          community_id: community.id,
          ..Default::default()
        }),
        context.clone(),
        admin.clone(),
      )
    };

    let blank = create(" \t ").await;
    assert!(matches!(blank, Err(error) if error.error_type == LemmyErrorType::InvalidPostAuthor));
    let custom = create("  张三  ").await?.into_inner().post_view.post;
    assert_eq!(custom.author_name.as_deref(), Some("张三"));
    assert_eq!(custom.creator_id, admin.person.id);

    let edit = |author_name: Option<String>| {
      edit_post(
        Json(EditPost {
          post_id: custom.id,
          author_name,
          ..Default::default()
        }),
        context.clone(),
        admin.clone(),
      )
    };

    let blank = edit(Some(" ".to_owned())).await;
    assert!(matches!(blank, Err(error) if error.error_type == LemmyErrorType::InvalidPostAuthor));
    let updated = edit(Some("李四".to_owned())).await?;
    assert_eq!(updated.post_view.post.author_name.as_deref(), Some("李四"));
    let unchanged = edit(None).await?;
    assert_eq!(
      unchanged.post_view.post.author_name.as_deref(),
      Some("李四")
    );
    assert_eq!(unchanged.post_view.post.creator_id, admin.person.id);

    let deleted = Post::permadelete_for_creator(pool, admin.person.id).await?;
    assert_eq!(deleted.len(), 2);
    assert!(deleted.iter().all(|post| post.author_name.is_none()));
    LocalSite::delete(pool).await?;
    Instance::delete(pool, admin.person.instance_id).await?;
    data.delete(pool).await?;
    Ok(())
  }

  #[tokio::test]
  #[serial]
  async fn test_must_join_community_to_post() -> LemmyResult<()> {
    let context = LemmyContext::init_test_context().await;
    let pool = &mut context.pool();
    let data = TestData::create(pool).await?;

    let outsider = LocalUserView::create_test_user(pool, "join_outsider", "", false).await?;
    let member = LocalUserView::create_test_user(pool, "join_member", "", false).await?;
    let moderator = LocalUserView::create_test_user(pool, "join_moderator", "", false).await?;
    let admin = LocalUserView::create_test_user(pool, "join_admin", "", true).await?;

    let community = Community::create(
      pool,
      &CommunityInsertForm::new(
        data.instance.id,
        "join_test".to_string(),
        "pubkey".to_string(),
      ),
    )
    .await?;
    CommunityActions::follow(
      pool,
      &CommunityFollowerForm::new(
        community.id,
        member.person.id,
        CommunityFollowerState::Accepted,
      ),
    )
    .await?;
    CommunityActions::join(
      pool,
      &CommunityModeratorForm::new(community.id, moderator.person.id),
    )
    .await?;

    let res = post_as(&context, &community, &outsider).await;
    assert!(res.is_err_and(|e| e.error_type == LemmyErrorType::MustJoinCommunityToPost));

    // A follow that's still waiting for approval isn't enough
    CommunityActions::follow(
      pool,
      &CommunityFollowerForm::new(
        community.id,
        outsider.person.id,
        CommunityFollowerState::Pending,
      ),
    )
    .await?;
    let res = post_as(&context, &community, &outsider).await;
    assert!(res.is_err_and(|e| e.error_type == LemmyErrorType::MustJoinCommunityToPost));

    post_as(&context, &community, &member).await?;
    post_as(&context, &community, &moderator).await?;
    post_as(&context, &community, &admin).await?;

    LocalSite::delete(pool).await?;
    Instance::delete(pool, outsider.person.instance_id).await?;
    data.delete(pool).await?;
    Ok(())
  }
}
