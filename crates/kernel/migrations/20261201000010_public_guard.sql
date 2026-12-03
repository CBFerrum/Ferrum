-- S4-P5: challenges of the public guard already spent (crate::guard, BD-94): a challenge passes once. A cluster table
-- (no workspace column, like rate_window): the digest is of a token whose signature covers the workspace, and it holds
-- nothing personal. Swept with the rate windows.
create table guard_spent (
  digest bytea primary key check (length(digest) = 32),
  until timestamptz not null
);
create index guard_spent_until on guard_spent (until);
