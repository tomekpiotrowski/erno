use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(UserTokens::Table)
                    .add_column_if_not_exists(
                        ColumnDef::new(UserTokens::ReplacedAt)
                            .timestamp_with_time_zone()
                            .null(),
                    )
                    .add_column_if_not_exists(ColumnDef::new(UserTokens::FamilyId).uuid().null())
                    .to_owned(),
            )
            .await?;

        manager
            .create_index(
                Index::create()
                    .name("idx_user_tokens_family_id")
                    .table(UserTokens::Table)
                    .col(UserTokens::FamilyId)
                    .if_not_exists()
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_index(Index::drop().name("idx_user_tokens_family_id").to_owned())
            .await?;

        manager
            .alter_table(
                Table::alter()
                    .table(UserTokens::Table)
                    .drop_column(UserTokens::FamilyId)
                    .drop_column(UserTokens::ReplacedAt)
                    .to_owned(),
            )
            .await
    }
}

#[derive(DeriveIden)]
enum UserTokens {
    Table,
    ReplacedAt,
    FamilyId,
}
