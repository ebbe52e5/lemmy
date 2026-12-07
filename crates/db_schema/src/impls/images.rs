use crate::source::images::{
  ImageDetails,
  ImageDetailsInsertForm,
  LocalImage,
  LocalImageForm,
  RemoteImage,
};
use diesel::{
  BoolExpressionMethods,
  ExpressionMethods,
  QueryDsl,
  dsl::exists,
  insert_into,
  select,
};
use diesel_async::{RunQueryDsl, scoped_futures::ScopedFutureExt};
use lemmy_db_schema_file::{
  PersonId,
  schema::{image_details, local_image, remote_image},
};
use lemmy_diesel_utils::{
  connection::{DbPool, get_conn},
  dburl::DbUrl,
  utils::functions::image_in_use,
};
use lemmy_utils::error::{LemmyErrorExt, LemmyErrorType, LemmyResult};
use url::Url;

impl LocalImage {
  pub async fn create(
    pool: &mut DbPool<'_>,
    form: &LocalImageForm,
    image_details_form: &ImageDetailsInsertForm,
  ) -> LemmyResult<Self> {
    let conn = &mut get_conn(pool).await?;
    conn
      .run_transaction(|conn| {
        async move {
          let local_insert = insert_into(local_image::table)
            .values(form)
            .get_result::<Self>(conn)
            .await
            .with_lemmy_type(LemmyErrorType::CouldntCreate);

          ImageDetails::create(&mut conn.into(), image_details_form).await?;

          local_insert
        }
        .scope_boxed()
      })
      .await
  }

  pub async fn validate_by_alias_and_user(
    pool: &mut DbPool<'_>,
    alias: &str,
    person_id: PersonId,
  ) -> LemmyResult<()> {
    let conn = &mut get_conn(pool).await?;

    select(exists(
      local_image::table.filter(
        local_image::pictrs_alias
          .eq(alias)
          .and(local_image::person_id.eq(person_id)),
      ),
    ))
    .get_result::<bool>(conn)
    .await?
    .then_some(())
    .ok_or(LemmyErrorType::NotFound.into())
  }

  /// zhifou.io Lemmy fork: whether any content still shows this uploaded file.
  pub async fn in_use(pool: &mut DbPool<'_>, alias: &str) -> LemmyResult<bool> {
    let conn = &mut get_conn(pool).await?;
    select(image_in_use(alias))
      .get_result::<bool>(conn)
      .await
      .with_lemmy_type(LemmyErrorType::NotFound)
  }

  pub async fn delete_by_alias(pool: &mut DbPool<'_>, alias: &str) -> LemmyResult<Self> {
    let conn = &mut get_conn(pool).await?;
    diesel::delete(local_image::table.filter(local_image::pictrs_alias.eq(alias)))
      .get_result(conn)
      .await
      .with_lemmy_type(LemmyErrorType::Deleted)
  }

  /// Delete many aliases. Should be used with a pictrs purge.
  pub async fn delete_by_aliases(pool: &mut DbPool<'_>, aliases: &[String]) -> LemmyResult<usize> {
    let conn = &mut get_conn(pool).await?;
    diesel::delete(local_image::table.filter(local_image::pictrs_alias.eq_any(aliases)))
      .execute(conn)
      .await
      .with_lemmy_type(LemmyErrorType::Deleted)
  }
}

impl RemoteImage {
  pub async fn create(pool: &mut DbPool<'_>, links: Vec<Url>) -> LemmyResult<usize> {
    let conn = &mut get_conn(pool).await?;
    let forms = links
      .into_iter()
      .map(|url| remote_image::dsl::link.eq::<DbUrl>(url.into()))
      .collect::<Vec<_>>();
    insert_into(remote_image::table)
      .values(forms)
      .on_conflict_do_nothing()
      .execute(conn)
      .await
      .with_lemmy_type(LemmyErrorType::CouldntCreate)
  }

  pub async fn validate(pool: &mut DbPool<'_>, link_: DbUrl) -> LemmyResult<()> {
    let conn = &mut get_conn(pool).await?;

    select(exists(
      remote_image::table.filter(remote_image::link.eq(link_)),
    ))
    .get_result::<bool>(conn)
    .await?
    .then_some(())
    .ok_or(LemmyErrorType::NotFound.into())
  }
}

impl ImageDetails {
  pub async fn create(pool: &mut DbPool<'_>, form: &ImageDetailsInsertForm) -> LemmyResult<usize> {
    let conn = &mut get_conn(pool).await?;

    insert_into(image_details::table)
      .values(form)
      .on_conflict_do_nothing()
      .execute(conn)
      .await
      .with_lemmy_type(LemmyErrorType::CouldntCreate)
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::source::{
    comment::{Comment, CommentInsertForm, CommentUpdateForm},
    community::{Community, CommunityInsertForm},
    instance::Instance,
    person::{Person, PersonInsertForm, PersonUpdateForm},
    post::{Post, PostInsertForm, PostUpdateForm},
  };
  use lemmy_diesel_utils::{connection::build_db_pool_for_tests, traits::Crud};
  use serial_test::serial;

  #[tokio::test]
  #[serial]
  async fn test_in_use() -> LemmyResult<()> {
    let pool = &build_db_pool_for_tests();
    let pool = &mut pool.into();

    let instance = Instance::read_or_create(pool, "my_domain.tld").await?;
    let person =
      Person::create(pool, &PersonInsertForm::test_form(instance.id, "uploader")).await?;
    let community = Community::create(
      pool,
      &CommunityInsertForm::new(
        instance.id,
        "image_in_use".to_string(),
        "pubkey".to_string(),
      ),
    )
    .await?;

    let alias = "5f0c1f6e-0b0e-4c39-9d1f-6e5d2b7a9c11.webm";
    let image_url = format!("https://lemmy-alpha/api/v4/image/{alias}");
    assert!(!LocalImage::in_use(pool, alias).await?);

    // A post whose url is the file
    let post_form = PostInsertForm {
      url: Some(Url::parse(&image_url)?.into()),
      ..PostInsertForm::new("Video".into(), person.id, community.id)
    };
    let post = Post::create(pool, &post_form).await?;
    assert!(LocalImage::in_use(pool, alias).await?);
    assert!(!LocalImage::in_use(pool, "some-other-alias.webp").await?);

    // Deleting the post frees the file
    let deleted = PostUpdateForm {
      deleted: Some(true),
      ..Default::default()
    };
    Post::update(pool, post.id, &deleted).await?;
    assert!(!LocalImage::in_use(pool, alias).await?);

    // A comment embedding it in markdown
    let comment = Comment::create(
      pool,
      &CommentInsertForm::new(
        person.id,
        post.id,
        community.id,
        format!("Look ![]({image_url})"),
      ),
      None,
    )
    .await?;
    assert!(LocalImage::in_use(pool, alias).await?);
    let deleted = CommentUpdateForm {
      deleted: Some(true),
      ..Default::default()
    };
    Comment::update(pool, comment.id, &deleted).await?;
    assert!(!LocalImage::in_use(pool, alias).await?);

    // A profile avatar
    let avatar = PersonUpdateForm {
      avatar: Some(Some(Url::parse(&image_url)?.into())),
      ..Default::default()
    };
    Person::update(pool, person.id, &avatar).await?;
    assert!(LocalImage::in_use(pool, alias).await?);

    Instance::delete(pool, instance.id).await?;
    Ok(())
  }
}
