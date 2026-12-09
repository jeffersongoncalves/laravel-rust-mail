use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.schema()
        .create("mail_templates", |table| {
            table.uuid("id").primary();
            table.string("key").unique();
            table.string("name");
            table.string("mailable_class").nullable();
            table.json("subject");
            table.json("html_body");
            table.json("text_body").nullable();
            table.json("variables").nullable();
            table.long_text("layout").nullable();
            table.string("tenant_id").nullable().index();
            table.boolean("is_active").default(true);
            table.timestamps();
        })
        .await?;
    tx.schema()
        .create("mail_logs", |table| {
            table.uuid("id").primary();
            table.string("mailer").nullable();
            table.string("subject").nullable();
            table.json("from").nullable();
            table.json("to").nullable();
            table.json("cc").nullable();
            table.json("bcc").nullable();
            table.json("reply_to").nullable();
            table.long_text("html_body").nullable();
            table.long_text("text_body").nullable();
            table.json("headers").nullable();
            table.json("attachments").nullable();
            table.json("metadata").nullable();
            // PHP adds `tags` in a later migration (add_tags_to_mail_logs_table).
            table.json("tags").nullable();
            table.string("status").default("pending").index();
            table.string("provider_message_id").nullable().index();
            table.nullable_uuid_morphs("mailable");
            table.foreign_uuid("mail_template_id").nullable().index();
            table.string("tenant_id").nullable().index();
            table.timestamps();
            table.index("created_at");
        })
        .await?;
    tx.schema()
        .create("mail_template_versions", |table| {
            table.uuid("id").primary();
            table
                .foreign_uuid("mail_template_id")
                .references("mail_templates")
                .cascade_on_delete();
            table.json("subject");
            table.json("html_body");
            table.json("text_body").nullable();
            table.string("change_note").nullable();
            table.string("author").nullable();
            table.integer("version_number");
            table.timestamp("created_at");
        })
        .await?;
    tx.schema()
        .create("mail_tracking_events", |table| {
            table.uuid("id").primary();
            table
                .foreign_uuid("mail_log_id")
                .references("mail_logs")
                .cascade_on_delete();
            table.string("type");
            table.string("provider");
            table.string("provider_event_id").nullable().index();
            table.json("payload").nullable();
            table.string("recipient").nullable();
            table.string("url").nullable();
            table.string("bounce_type").nullable();
            table.timestamp("occurred_at").nullable();
            table.timestamp("created_at");
            table.index(["mail_log_id", "type"]);
        })
        .await?;
    tx.schema()
        .create("mail_suppressions", |table| {
            table.uuid("id").primary();
            table.string("email").index();
            table.string("reason");
            table.string("provider").nullable();
            table.foreign_uuid("mail_log_id").nullable().index();
            table.timestamp("suppressed_at");
            table.string("tenant_id").nullable().index();
            table.unique(["email", "tenant_id"]);
        })
        .await
}
