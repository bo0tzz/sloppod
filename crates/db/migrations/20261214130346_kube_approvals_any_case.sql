-- `20261214100311_kube_builtin` matched standing approvals' targets as written, but approvals are matched without
-- regard to case (`db::matching_standing_approval`): one left for `Kube` or `KUBE` would approve requests for the
-- built-in `kube` unseen. Its owner's own capability was renamed, so it goes; the owner approves the new name again.
delete from standing_approvals where kind = 'sloppod.grant.request' and lower(target) = 'kube';
