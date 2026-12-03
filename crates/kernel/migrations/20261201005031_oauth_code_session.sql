-- API review L11 (gapclose/reports/platform-api-review.md): a customer's code remembers the session its redemption
-- opened, so a replay of the code (it leaked) ends that session. A new column with no default: no rewrite.
alter table oauth_code add column session uuid;
