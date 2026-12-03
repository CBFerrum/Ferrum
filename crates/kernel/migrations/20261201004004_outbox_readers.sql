-- S14-1 (S14-review L-d): the people's webhooks that may hear of a deletion, decided in the deleter's transaction, kept
-- beside the event rather than in the payload automations, processes and app sinks read.
alter table outbox add column webhook_readers uuid[];
