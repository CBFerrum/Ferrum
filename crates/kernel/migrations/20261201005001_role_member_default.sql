-- A package role every member holds without being given it (N1, RoleDef.member_default): read and named actions only.
-- A constant default: no rewrite; an older build never reads it, and its roles hold no such mark.
alter table role add column member_default boolean not null default false;
