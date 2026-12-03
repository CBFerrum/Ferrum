-- no-transaction
-- Who reports to a person (S9 §2.3.1): the reporting-lines page and the repair read `app_user` by manager. One statement:
-- PostgreSQL runs the statements of one message in one transaction, where no index is built concurrently.
create index concurrently if not exists app_user_manager on app_user (tenant_id, manager_id) where manager_id is not null;
