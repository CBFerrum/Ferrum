-- Messages both ways (S2-P1): a reply is kept beside the sends, filed on the record of the latest send to that number;
-- who wrote a person's own words; what each send counts and costs. Constraints are added `not valid`: every row an
-- older build writes (direction 'out', no cost) passes them, and nothing is scanned while writes wait.
alter table message_send alter column template drop not null;
alter table message_send add column direction text not null default 'out';
alter table message_send add column sent_by uuid;          -- the person whose words or click sent it; null for automations
alter table message_send add column units int;             -- text: segments; chat: 1 for a provider template, 0 free text
alter table message_send add column cost numeric(18, 6);
alter table message_send add column cost_currency text;
alter table message_send add column cost_source text;
alter table message_send add constraint message_send_direction -- window: safe, an older build's rows take the default 'out'
  check (direction in ('out', 'in')) not valid;
alter table message_send drop constraint message_send_state_check;
alter table message_send add constraint message_send_state_check -- window: safe, an older build writes only states this allows
  check (state in ('queued', 'held', 'sent', 'delivered', 'failed', 'skipped', 'received')) not valid;
alter table message_send add constraint message_send_received_is_in -- window: safe, an older build writes 'out' and never 'received'
  check ((direction = 'in') = (state = 'received')) not valid;
alter table message_send add constraint message_send_cost -- window: safe, an older build writes no units and no cost
  check (units >= 0 and cost >= 0 and cost_currency ~ '^[A-Z]{3}$' and cost_source in ('estimate', 'provider')) not valid;
alter table message_send add constraint message_send_cost_whole -- window: safe, an older build writes no cost
  check ((cost is null) = (cost_currency is null) and (cost is null) = (cost_source is null)) not valid;
-- A reply is taken once by its row (message_send_inbound, the next file): the old replay guard goes.
drop table message_reply_seen -- window: safe, an older build's stop or start reply fails while both run, and its provider sends it again
;
