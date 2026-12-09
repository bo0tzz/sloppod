-- An author's update of a proposal's title or description during a review round (ADR 24): a verdict on that round
-- judged what the proposal said before, so it doesn't pass the proposal on.
alter table reviews add column edited boolean not null default false;
