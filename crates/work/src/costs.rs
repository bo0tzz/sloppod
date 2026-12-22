//! What work items cost, and what an item is likely to cost before work on it starts (ADR 37). An item's cost is what
//! the sessions ever linked to it spent (`work_session_items`), each split evenly between the items it was ever linked
//! to, with the sub-sessions under it that aren't linked to items of their own. What a session spent is read from the
//! metrics store as it goes quiet (`session_costs`, the runtime's `costs`), leaving out what Claude Code counted on
//! endpoint models, which it prices at Opus's rates whatever the model: what a session spent on those is its tokens
//! of each type (`session_tokens`) times the model's price for that type, as its endpoint publishes it
//! (`endpoint_prices`, `sloppod_provisions::prices`). A session with tokens of a model that has no price leaves its
//! items uncosted. Everything here is worked out from those rows as it's read, with no query of the store.
//!
//! The graph's estimate of an item is the median cost of the costed items under its nearest ancestor that has at
//! least [`NEIGHBOURS`] of them, or else of all the graph's. With fewer than [`ENOUGH`] costed items there is none.
//! A model's estimate (`estimates`), corrected by the factor the costed items give, is averaged with it (the geometric
//! mean); without one, or until there are [`FACTOR_FROM`] items to work out the factor from, the graph's stands alone.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::PgPool;
use uuid::Uuid;

/// The fewest costed items a graph needs before it estimates anything.
pub const ENOUGH: usize = 10;
/// The fewest costed items under an ancestor for it to be the one an estimate goes by.
pub const NEIGHBOURS: usize = 3;
/// The fewest costed items with a model's estimate that the correction factor is worked out from.
pub const FACTOR_FROM: usize = 10;
/// The least a cost counts as, in dollars, so a session that spent nothing doesn't make a ratio infinite.
const LEAST: f64 = 0.01;

/// An item's estimate: the graph's, averaged with the model's where there is one.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Estimate {
    /// The figure for one item, in dollars: the geometric mean of the graph's and the corrected model's, or the
    /// graph's alone.
    pub usd: f64,
    /// The neighbours' median, in dollars: the graph's estimate.
    pub graph_usd: f64,
    /// The model's estimate, corrected by the factor, in dollars.
    pub model_usd: Option<f64>,
    /// The neighbours' mean, in dollars: the figure for adding items up, since cost is skewed.
    pub mean_usd: f64,
    /// The ancestor whose items it goes by; `None` for the whole graph's.
    pub ancestor: Option<Uuid>,
    /// How many costed items it goes by.
    pub neighbours: usize,
}

/// A graph's items as far as costs go: where each sits, and what each done one cost.
#[derive(Debug, Clone, Default)]
pub struct Costs {
    /// Each item's parent.
    parents: HashMap<Uuid, Option<Uuid>>,
    children: HashMap<Uuid, Vec<Uuid>>,
    /// What each costed item cost, in dollars: done, with sessions, every one of them read whole.
    actual: HashMap<Uuid, f64>,
    /// The model's latest estimate of each item, as it answered.
    model: HashMap<Uuid, f64>,
    /// The model's estimate each costed item is compared with for the correction factor, as it answered: the one it
    /// had when its work started (`true`), or else one made once it was done (a backfill).
    judged: HashMap<Uuid, (f64, bool)>,
}

impl Costs {
    /// From each item with its parent, and what the costed ones cost.
    pub fn new(
        items: impl IntoIterator<Item = (Uuid, Option<Uuid>)>,
        actual: HashMap<Uuid, f64>,
    ) -> Self {
        let parents: HashMap<Uuid, Option<Uuid>> = items.into_iter().collect();
        let mut children: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
        for (id, parent) in &parents {
            if let Some(parent) = parent {
                children.entry(*parent).or_default().push(*id);
            }
        }
        Self {
            parents,
            children,
            actual,
            model: HashMap::new(),
            judged: HashMap::new(),
        }
    }

    /// With the model's estimates: the latest of each item, and those costed items are compared with.
    pub fn with_model(
        mut self,
        model: HashMap<Uuid, f64>,
        judged: HashMap<Uuid, (f64, bool)>,
    ) -> Self {
        self.model = model;
        self.judged = judged
            .into_iter()
            .filter(|(id, _)| self.actual.contains_key(id))
            .collect();
        self
    }

    /// The model's latest estimate of an item, as it answered.
    pub fn model(&self, item: Uuid) -> Option<f64> {
        self.model.get(&item).copied()
    }

    /// How many costed items have a model's estimate to compare with, and how many of those had it before their work
    /// started.
    pub fn judged(&self) -> (usize, usize) {
        let started = self.judged.values().filter(|(_, started)| *started).count();
        (self.judged.len(), started)
    }

    /// Whether a costed item has a model's estimate to compare with.
    pub fn is_judged(&self, item: Uuid) -> bool {
        self.judged.contains_key(&item)
    }

    /// What the model's estimates are multiplied by: the median ratio of actual cost to the model's estimate over the
    /// costed items that had one before their work started, or, until [`FACTOR_FROM`] have, over those with any.
    /// `except` is left out, for estimating it from the others. `None` with fewer than [`FACTOR_FROM`].
    pub fn factor(&self, except: Option<Uuid>) -> Option<f64> {
        let judged = || {
            self.judged
                .iter()
                .filter(move |(id, _)| Some(**id) != except)
        };
        let started_only = judged().filter(|(_, (_, started))| *started).count() >= FACTOR_FROM;
        let ratios: Vec<f64> = judged()
            .filter(|(_, (_, started))| *started || !started_only)
            .filter_map(|(id, (model, _))| Some(self.actual.get(id)?.max(LEAST) / model.max(LEAST)))
            .collect();
        if ratios.len() < FACTOR_FROM {
            return None;
        }
        median(ratios)
    }

    /// What a done item cost, once it's costed.
    pub fn actual(&self, item: Uuid) -> Option<f64> {
        self.actual.get(&item).copied()
    }

    /// How many of the graph's items are costed.
    pub fn costed(&self) -> usize {
        self.actual.len()
    }

    /// Whether the graph has enough costed items to estimate anything.
    pub fn enough(&self) -> bool {
        self.costed() >= ENOUGH
    }

    /// An item's estimate, leaving its own cost out, with the model's latest; `None` until the graph has [`ENOUGH`].
    pub fn estimate(&self, item: Uuid) -> Option<Estimate> {
        if !self.enough() {
            return None;
        }
        self.combined(item, self.model(item))
    }

    /// The graph's estimate of `item` averaged with the model's estimate `model` (as it answered), corrected by the
    /// factor the other items give.
    fn combined(&self, item: Uuid, model: Option<f64>) -> Option<Estimate> {
        let mut estimate = self.by_neighbours(item)?;
        if let Some(model) = model.and_then(|model| Some(model * self.factor(Some(item))?)) {
            estimate.model_usd = Some(model);
            estimate.usd = (estimate.graph_usd * model).sqrt();
        }
        Some(estimate)
    }

    /// The graph's estimate alone.
    pub fn by_neighbours(&self, item: Uuid) -> Option<Estimate> {
        let mut ancestor = self.parents.get(&item).copied().flatten();
        while let Some(id) = ancestor {
            let costs = self.costs_under(id, item);
            if costs.len() >= NEIGHBOURS {
                return Some(estimate(costs, Some(id)));
            }
            ancestor = self.parents.get(&id).copied().flatten();
        }
        let costs: Vec<f64> = self
            .actual
            .iter()
            .filter(|(id, _)| **id != item)
            .map(|(_, cost)| *cost)
            .collect();
        (!costs.is_empty()).then(|| estimate(costs, None))
    }

    /// The costs of the costed items under `ancestor`, at any depth, but `except`.
    fn costs_under(&self, ancestor: Uuid, except: Uuid) -> Vec<f64> {
        self.costed_under(Some(ancestor), except)
            .into_iter()
            .map(|(_, cost)| cost)
            .collect()
    }

    /// The costed items under `ancestor` at any depth (in the whole graph, for `None`) but `except`, with their costs.
    pub fn costed_under(&self, ancestor: Option<Uuid>, except: Uuid) -> Vec<(Uuid, f64)> {
        let Some(ancestor) = ancestor else {
            return self
                .actual
                .iter()
                .filter(|(id, _)| **id != except)
                .map(|(id, cost)| (*id, *cost))
                .collect();
        };
        let mut costs = Vec::new();
        let mut next = vec![ancestor];
        while let Some(id) = next.pop() {
            for child in self.children.get(&id).into_iter().flatten() {
                if *child != except
                    && let Some(cost) = self.actual.get(child)
                {
                    costs.push((*child, *cost));
                }
                next.push(*child);
            }
        }
        costs
    }

    /// An item's parent.
    pub fn parent(&self, item: Uuid) -> Option<Uuid> {
        self.parents.get(&item).copied().flatten()
    }

    /// The factor that held half of the costed items within it around their estimates, each estimated from the others
    /// (averaged with the model's estimate it's compared with, where it has one): an estimate's range is it divided
    /// and multiplied by this. `None` until the graph has more than [`ENOUGH`].
    pub fn spread(&self) -> Option<f64> {
        if self.costed() <= ENOUGH {
            return None;
        }
        let factors = self
            .actual
            .iter()
            .filter_map(|(id, cost)| {
                let model = self.judged.get(id).map(|(model, _)| *model);
                let estimate = self.combined(*id, model)?.usd.max(LEAST);
                let cost = cost.max(LEAST);
                Some((cost / estimate).max(estimate / cost))
            })
            .collect();
        median(factors)
    }
}

fn estimate(costs: Vec<f64>, ancestor: Option<Uuid>) -> Estimate {
    let neighbours = costs.len();
    let mean_usd = costs.iter().sum::<f64>() / neighbours as f64;
    let usd = median(costs).unwrap_or(0.0);
    Estimate {
        usd,
        graph_usd: usd,
        model_usd: None,
        mean_usd,
        ancestor,
        neighbours,
    }
}

fn median(mut values: Vec<f64>) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(f64::total_cmp);
    let middle = values.len() / 2;
    Some(if values.len().is_multiple_of(2) {
        (values[middle - 1] + values[middle]) / 2.0
    } else {
        values[middle]
    })
}

/// An item's latest model estimate, whether it was made once the item was done, and the one it had when its work
/// started.
type ModelRow = (Uuid, Option<f64>, Option<bool>, Option<f64>);

/// What an item's sessions spent, as last read.
struct Spent {
    dollars: f64,
    /// Every one of them is settled and read whole since it last acted.
    whole: bool,
    /// Every one of them was read whole so far: what keeps it from being `whole` is only a session woken since, not yet
    /// read again. A session never read, one on Codex, one whose spend the store lost, or one with tokens of an
    /// endpoint model that has no price, or with cost readings on an endpoint and no tokens there, leaves it `false`.
    pending: bool,
}

/// What each of a graph's items' sessions spent, as last read.
async fn spent(db: &PgPool, graph: Uuid) -> sqlx::Result<HashMap<Uuid, Spent>> {
    // Each linked session's share of an item: what it and the sub-sessions under it that aren't linked to items of
    // their own spent, split between the items it was ever linked to, and whether all of that was read whole.
    // A session's tokens on endpoint models are priced with what their endpoints publish (`endpoint_prices`); one
    // with tokens of a model or type that has no price, whose tokens were never read, or whose cost counter named an
    // endpoint it has no tokens of (its token telemetry was lost), is unpriced.
    // A model with no cache prices of its own is charged its input price for cached tokens, as `prices::Prices::of`.
    let shares: Vec<(Uuid, f64, bool, bool)> = sqlx::query_as(
        "with recursive linked as ( \
             select w.item_id, w.session_id from work_session_items w join work_items i on i.id = w.item_id \
             where i.graph_id = $1 \
         ), splits as ( \
             select session_id, count(*)::float8 as n from work_session_items \
             where session_id in (select session_id from linked) group by session_id \
         ), tree (root, id) as ( \
             select distinct session_id, session_id from linked \
             union \
             select t.root, c.id from tree t join sessions c on c.parent_id = t.id \
             where not exists (select 1 from work_session_items w where w.session_id = c.id) \
         ), endpoint as ( \
             select t.session_id, sum(t.tokens * pr.price) as dollars, bool_and(pr.price is not null) as priced \
             from session_tokens t left join endpoint_prices p on p.model = t.model \
             cross join lateral (select case when p.input is null or p.output is null then null \
               when t.type = 'input' then p.input when t.type = 'output' then p.output \
               when t.type = 'cacheRead' then coalesce(p.cache_read, p.input) \
               when t.type = 'cacheCreation' then coalesce(p.cache_creation, p.input) end as price) pr \
             where t.session_id in (select id from tree) and t.tokens > 0 group by t.session_id \
         ), roots as ( \
             select t.root, sum(coalesce(sp.dollars, 0) + coalesce(e.dollars, 0)) as dollars, \
               bool_and(coalesce(sp.whole, false) and sp.read_to >= s.active_at and p.tokens_to >= s.active_at \
                 and s.phase in ('parked', 'stopped') and q.priced) as whole, \
               bool_and(coalesce(sp.whole, false) and q.priced) as pending \
             from tree t join sessions s on s.id = t.id left join session_costs sp on sp.session_id = t.id \
             left join endpoint e on e.session_id = t.id \
             cross join lateral (select coalesce(sp.tokens_to, \
               case when cardinality(sp.endpoint_locations) = 0 then sp.read_to end) as tokens_to) p \
             cross join lateral (select coalesce(bool_and(exists (select 1 from session_tokens k \
               where k.session_id = t.id and k.tokens > 0 and split_part(k.model, ':', 2) = l)), true) as covered \
               from unnest(sp.endpoint_locations) l) c \
             cross join lateral (select coalesce(e.priced, true) and p.tokens_to is not null and c.covered as priced) q \
             group by t.root \
         ) \
         select l.item_id, r.dollars / s.n, r.whole, r.pending \
         from linked l join roots r on r.root = l.session_id join splits s on s.session_id = l.session_id",
    )
    .bind(graph)
    .fetch_all(db)
    .await?;
    let mut spent: HashMap<Uuid, Spent> = HashMap::new();
    for (item, dollars, whole, pending) in shares {
        let entry = spent.entry(item).or_insert(Spent {
            dollars: 0.0,
            whole: true,
            pending: true,
        });
        entry.dollars += dollars;
        entry.whole &= whole;
        entry.pending &= pending;
    }
    Ok(spent)
}

/// Keeps what each done item of every graph costs while all its sessions are settled and read whole, for [`load`] to
/// go by while one of them is woken again. The costs pass runs it each minute, once it has read what sessions spent.
pub async fn settle(db: &PgPool) -> sqlx::Result<()> {
    let graphs: Vec<Uuid> = sqlx::query_scalar(
        "select distinct i.graph_id from work_items i join work_session_items w on w.item_id = i.id \
         where i.state = 'done'",
    )
    .fetch_all(db)
    .await?;
    for graph in graphs {
        let (items, usd): (Vec<Uuid>, Vec<f64>) = spent(db, graph)
            .await?
            .into_iter()
            .filter(|(_, spent)| spent.whole)
            .map(|(item, spent)| (item, spent.dollars))
            .unzip();
        sqlx::query(
            "update work_item_costs c set settled_priced_usd = s.usd \
             from unnest($1::uuid[], $2::float8[]) as s (item_id, usd), work_items i \
             where c.item_id = s.item_id and i.id = s.item_id and i.state = 'done' \
               and c.settled_priced_usd is distinct from s.usd",
        )
        .bind(items)
        .bind(usd)
        .execute(db)
        .await?;
    }
    Ok(())
}

/// A graph's [`Costs`], from its items and the spend read of the sessions linked to them. A done item whose sessions
/// were all read whole, but one of them has been woken since and not read again, has the cost it had when they were
/// last all settled ([`settle`]); one with a session never read, or never to be read whole, has none.
pub async fn load(db: &PgPool, graph: Uuid) -> sqlx::Result<Costs> {
    let items: Vec<(Uuid, Option<Uuid>, String, Option<f64>)> = sqlx::query_as(
        "select i.id, i.parent_id, i.state, c.settled_priced_usd from work_items i \
         left join work_item_costs c on c.item_id = i.id where i.graph_id = $1",
    )
    .bind(graph)
    .fetch_all(db)
    .await?;
    let spent = spent(db, graph).await?;
    let actual = items
        .iter()
        .filter(|(_, _, state, _)| state == "done")
        .filter_map(|(id, _, _, settled)| match spent.get(id) {
            Some(spent) if spent.whole => Some((*id, spent.dollars)),
            Some(spent) if spent.pending => Some((*id, (*settled)?)),
            _ => None,
        })
        .collect();
    // The model's latest estimate of each item, whether it was made once the item was done, and the one the item had
    // when its work started.
    let estimates: Vec<ModelRow> = sqlx::query_as(
        "select i.id, e.usd, e.done, c.started_model_usd from work_items i \
         left join work_item_estimates e on e.item_id = i.id and e.usd is not null \
         left join work_item_costs c on c.item_id = i.id \
         where i.graph_id = $1 and (e.usd is not null or c.started_model_usd is not null)",
    )
    .bind(graph)
    .fetch_all(db)
    .await?;
    let mut model = HashMap::new();
    let mut judged = HashMap::new();
    for (id, usd, done, started) in estimates {
        if let Some(usd) = usd {
            model.insert(id, usd);
        }
        match (started, usd, done) {
            (Some(started), _, _) => {
                judged.insert(id, (started, true));
            }
            (None, Some(usd), Some(true)) => {
                judged.insert(id, (usd, false));
            }
            _ => {}
        }
    }
    Ok(Costs::new(
        items.into_iter().map(|(id, parent, _, _)| (id, parent)),
        actual,
    )
    .with_model(model, judged))
}

/// The estimate each of a graph's items had when its first session was linked, in dollars, for those that had one.
pub async fn started(db: &PgPool, graph: Uuid) -> sqlx::Result<HashMap<Uuid, f64>> {
    let rows: Vec<(Uuid, f64)> = sqlx::query_as(
        "select c.item_id, c.started_usd from work_item_costs c join work_items i on i.id = c.item_id \
         where i.graph_id = $1 and c.started_usd is not null",
    )
    .bind(graph)
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().collect())
}

/// Keeps the estimate, and the model's as it answered, of each item whose work has started since `since` (its first
/// session linked), for it to show next to the item's cost once it's done and for the correction factor. It runs
/// every minute, and the model isn't asked about an item from its first link until this has kept its estimate
/// (`estimates::due`), so what's kept is what the item showed then, but for an answer that was already on its way, or
/// another item getting its cost in that minute. An item whose work started before then (from before estimates were
/// kept) is noted with none, so it isn't looked at again.
pub async fn note_started(db: &PgPool, since: DateTime<Utc>) -> sqlx::Result<()> {
    let starting: Vec<(Uuid, Uuid, bool)> = sqlx::query_as(
        "select i.graph_id, i.id, min(w.linked_at) >= $1 from work_items i \
         join work_session_items w on w.item_id = i.id \
         where not exists (select 1 from work_item_costs c where c.item_id = i.id) \
         group by i.graph_id, i.id",
    )
    .bind(since)
    .fetch_all(db)
    .await?;
    let mut graphs: HashMap<Uuid, Costs> = HashMap::new();
    for (graph, item, recent) in starting {
        let (usd, model) = if recent {
            let costs = match graphs.entry(graph) {
                std::collections::hash_map::Entry::Occupied(costs) => costs.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(load(db, graph).await?)
                }
            };
            (costs.estimate(item).map(|e| e.usd), costs.model(item))
        } else {
            (None, None)
        };
        sqlx::query(
            "insert into work_item_costs (item_id, started_usd, started_model_usd) values ($1, $2, $3) \
             on conflict do nothing",
        )
        .bind(item)
        .bind(usd)
        .bind(model)
        .execute(db)
        .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::{LinkKind, Role};
    use crate::{Actor, NewItem, NewLink};

    const DEV: Actor = Actor {
        user: "dev",
        session: None,
    };

    async fn item(db: &PgPool, graph: Uuid, title: &str) -> Uuid {
        let new = NewItem {
            title: title.into(),
            description: String::new(),
            parent_id: None,
            after: None,
        };
        crate::create_item(db, DEV, graph, &new).await.unwrap().id
    }

    async fn link(db: &PgPool, item: Uuid, session: Uuid) -> Uuid {
        let new = NewLink {
            kind: LinkKind::Session,
            target: session.to_string(),
            role: Role::Related,
        };
        crate::add_link(db, DEV, item, &new).await.unwrap().id
    }

    async fn spent(db: &PgPool, session: Uuid, dollars: f64, whole: bool) {
        spent_on(db, session, dollars, whole, &[]).await;
    }

    /// [`spent`], with the endpoints its cost counter named.
    async fn spent_on(db: &PgPool, session: Uuid, dollars: f64, whole: bool, endpoints: &[&str]) {
        sqlx::query("update sessions set phase = 'parked', active_at = now() - interval '1 hour' where id = $1")
            .bind(session)
            .execute(db)
            .await
            .unwrap();
        sqlx::query(
            "insert into session_costs (session_id, dollars, read_to, whole, endpoint_locations) \
             values ($1, $2, now(), $3, $4)",
        )
        .bind(session)
        .bind(dollars)
        .bind(whole)
        .bind(endpoints)
        .execute(db)
        .await
        .unwrap();
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn an_item_costs_what_its_sessions_ever_linked_spent(db: PgPool) {
        let graph = crate::create_graph(&db, "dev", "costs").await.unwrap().id;
        let [handed_back, shared, other, unread, open] = [
            item(&db, graph, "a").await,
            item(&db, graph, "b").await,
            item(&db, graph, "c").await,
            item(&db, graph, "d").await,
            item(&db, graph, "e").await,
        ];
        // A session that handed its item back, and the one that finished it with a sub-session.
        let first = sloppod_db::test_util::session(&db, "dev").await;
        let second = sloppod_db::test_util::session(&db, "dev").await;
        let sub = sloppod_db::test_util::session(&db, "dev").await;
        sqlx::query("update sessions set parent_id = $2 where id = $1")
            .bind(sub)
            .bind(second)
            .execute(&db)
            .await
            .unwrap();
        let unlinked = link(&db, handed_back, first).await;
        crate::remove_link(&db, DEV, unlinked).await.unwrap();
        link(&db, handed_back, second).await;
        spent(&db, first, 2.0, true).await;
        spent(&db, second, 3.0, true).await;
        spent(&db, sub, 1.0, true).await;
        // A session linked to two items counts half towards each.
        let both = sloppod_db::test_util::session(&db, "dev").await;
        link(&db, shared, both).await;
        link(&db, other, both).await;
        spent(&db, both, 8.0, true).await;
        // One whose spend the store didn't have all of.
        let partly = sloppod_db::test_util::session(&db, "dev").await;
        link(&db, unread, partly).await;
        spent(&db, partly, 5.0, false).await;
        let working = sloppod_db::test_util::session(&db, "dev").await;
        link(&db, open, working).await;
        spent(&db, working, 5.0, true).await;
        sqlx::query("update work_items set state = 'done' where id = any($1)")
            .bind(vec![handed_back, shared, other, unread])
            .execute(&db)
            .await
            .unwrap();

        let costs = load(&db, graph).await.unwrap();
        assert_eq!(costs.actual(handed_back), Some(6.0));
        assert_eq!(costs.actual(shared), Some(4.0));
        assert_eq!(costs.actual(other), Some(4.0));
        assert_eq!(costs.actual(unread), None);
        // Not done yet.
        assert_eq!(costs.actual(open), None);
        assert_eq!(costs.costed(), 3);

        // Woken, and spending again: its items keep what they cost when they were last settled, until it's quiet and
        // read again; one never settled has none.
        for item in [handed_back, shared, other, unread] {
            sqlx::query("insert into work_item_costs (item_id) values ($1)")
                .bind(item)
                .execute(&db)
                .await
                .unwrap();
        }
        settle(&db).await.unwrap();
        let woken = async |session: Uuid| {
            sqlx::query("update sessions set phase = 'idle', active_at = now() + interval '1 minute' where id = $1")
                .bind(session)
                .execute(&db)
                .await
                .unwrap();
        };
        woken(sub).await;
        woken(partly).await;
        settle(&db).await.unwrap();
        let costs = load(&db, graph).await.unwrap();
        assert_eq!(costs.actual(handed_back), Some(6.0));
        assert_eq!(costs.actual(unread), None);
        sqlx::query("update sessions set phase = 'parked' where id = $1")
            .bind(sub)
            .execute(&db)
            .await
            .unwrap();
        sqlx::query(
            "update session_costs set dollars = 2.5, read_to = now() + interval '2 minutes' where session_id = $1",
        )
        .bind(sub)
        .execute(&db)
        .await
        .unwrap();
        assert_eq!(
            load(&db, graph).await.unwrap().actual(handed_back),
            Some(7.5)
        );
        // A settled item that gains a session not read yet, or one that's never read whole (on Codex), has none: what
        // it last settled at leaves out what that one spent.
        assert_eq!(costs.actual(other), Some(4.0));
        let unread_yet = sloppod_db::test_util::session(&db, "dev").await;
        link(&db, other, unread_yet).await;
        assert_eq!(load(&db, graph).await.unwrap().actual(other), None);
        spent(&db, unread_yet, 1.0, false).await;
        sqlx::query("update sessions set phase = 'idle', active_at = now() + interval '1 minute' where id = $1")
            .bind(both)
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(load(&db, graph).await.unwrap().actual(other), None);
        // An item that's done no more has no cost, settled or not.
        sqlx::query("update work_items set state = 'active' where id = $1")
            .bind(handed_back)
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(load(&db, graph).await.unwrap().actual(handed_back), None);
    }

    /// Keeps the tokens `session` used on an endpoint model, by type, as read as far as its cost.
    async fn tokens_used(db: &PgPool, session: Uuid, model: &str, tokens: &[(&str, f64)]) {
        for (kind, count) in tokens {
            sqlx::query("insert into session_tokens (session_id, model, type, tokens) values ($1, $2, $3, $4)")
                .bind(session)
                .bind(model)
                .bind(kind)
                .bind(count)
                .execute(db)
                .await
                .unwrap();
        }
        sqlx::query("update session_costs set tokens_to = read_to where session_id = $1")
            .bind(session)
            .execute(db)
            .await
            .unwrap();
    }

    /// Keeps a model's prices per token, as its endpoint publishes them.
    async fn priced(
        db: &PgPool,
        model: &str,
        input: Option<f64>,
        output: Option<f64>,
        cache_read: Option<f64>,
    ) {
        sqlx::query(
            "insert into endpoint_prices (model, input, output, cache_read, fetched_at) values ($1, $2, $3, $4, now())",
        )
        .bind(model)
        .bind(input)
        .bind(output)
        .bind(cache_read)
        .execute(db)
        .await
        .unwrap();
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_session_on_an_endpoint_model_costs_its_tokens_at_the_model_s_prices(db: PgPool) {
        let graph = crate::create_graph(&db, "dev", "costs").await.unwrap().id;
        let [flash, moved, free, half, unread] = [
            item(&db, graph, "a").await,
            item(&db, graph, "b").await,
            item(&db, graph, "c").await,
            item(&db, graph, "d").await,
            item(&db, graph, "e").await,
        ];
        let session = async |item: Uuid| {
            let session = sloppod_db::test_util::session(&db, "dev").await;
            link(&db, item, session).await;
            session
        };
        let deepseek = "endpoint:litellm/ai/main:deepseek-v4.1-flash";
        priced(&db, deepseek, Some(2.7e-7), Some(1.1e-6), Some(7e-8)).await;
        priced(&db, "endpoint:team:half", Some(1e-6), None, None).await;
        // Claude Code counted it at Opus's rates, which the runtime left out; its tokens are priced at the model's,
        // and with no cache-write price of its own, cache writes at its input price.
        let on_flash = session(flash).await;
        spent_on(&db, on_flash, 0.0, true, &["litellm/ai/main"]).await;
        tokens_used(
            &db,
            on_flash,
            deepseek,
            &[
                ("input", 1_000_000.0),
                ("output", 100_000.0),
                ("cacheRead", 2_000_000.0),
                ("cacheCreation", 100_000.0),
            ],
        )
        .await;
        // On a Claude model for a while, and an endpoint's: the two add up.
        let back = session(moved).await;
        spent_on(&db, back, 3.0, true, &["litellm/ai/main"]).await;
        tokens_used(&db, back, deepseek, &[("input", 1_000_000.0)]).await;
        // A model whose endpoint publishes no price, or no output price: unpriced, not free, so its item is uncosted.
        let on_free = session(free).await;
        spent_on(&db, on_free, 0.0, true, &["team"]).await;
        tokens_used(&db, on_free, "endpoint:team:free", &[("input", 10.0)]).await;
        let on_half = session(half).await;
        spent_on(&db, on_half, 0.0, true, &["team"]).await;
        tokens_used(&db, on_half, "endpoint:team:half", &[("input", 10.0)]).await;
        // Read before tokens were: its cost counter named an endpoint, so its tokens are still to be read.
        let not_read = session(unread).await;
        spent_on(&db, not_read, 0.0, true, &["litellm/ai/main"]).await;
        sqlx::query("update work_items set state = 'done' where graph_id = $1")
            .bind(graph)
            .execute(&db)
            .await
            .unwrap();

        let costs = load(&db, graph).await.unwrap();
        let near = |actual: Option<f64>, expected: f64| {
            actual.is_some_and(|actual| (actual - expected).abs() < 1e-9)
        };
        // 0.27 input, 0.11 output, 0.14 cache reads, 0.027 cache writes.
        assert!(
            near(costs.actual(flash), 0.547),
            "{:?}",
            costs.actual(flash)
        );
        assert!(near(costs.actual(moved), 3.27), "{:?}", costs.actual(moved));
        assert_eq!(costs.actual(free), None);
        assert_eq!(costs.actual(half), None);
        assert_eq!(costs.actual(unread), None);
        // Once the model has a price, its sessions' items are costed.
        priced(&db, "endpoint:team:free", Some(0.0), Some(0.0), None).await;
        let costs = load(&db, graph).await.unwrap();
        assert_eq!(costs.actual(free), Some(0.0));
    }

    fn ids(n: usize) -> Vec<Uuid> {
        (0..n).map(|_| Uuid::now_v7()).collect()
    }

    #[test]
    fn too_few_costed_items_estimate_nothing() {
        let items = ids(10);
        let actual = items[..9].iter().map(|id| (*id, 4.0)).collect();
        let costs = Costs::new(items.iter().map(|id| (*id, None)), actual);
        assert!(!costs.enough());
        assert_eq!(costs.estimate(items[9]), None);
        assert_eq!(costs.spread(), None);
    }

    #[test]
    fn an_estimate_goes_by_the_nearest_ancestor_with_enough_costed_items() {
        // A top item with a part that has two costed parts of its own, and three more costed parts besides; and ten
        // items elsewhere that cost much more.
        let [top, part, item] = [Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7()];
        let close = ids(2);
        let further = ids(3);
        let elsewhere = ids(10);
        let mut items = vec![(top, None), (part, Some(top)), (item, Some(part))];
        items.extend(close.iter().map(|id| (*id, Some(part))));
        items.extend(further.iter().map(|id| (*id, Some(top))));
        items.extend(elsewhere.iter().map(|id| (*id, None)));
        let mut actual: HashMap<Uuid, f64> = HashMap::new();
        actual.extend(close.iter().map(|id| (*id, 1.0)));
        actual.extend(further.iter().zip([2.0, 3.0, 10.0]).map(|(id, c)| (*id, c)));
        actual.extend(elsewhere.iter().map(|id| (*id, 50.0)));
        let costs = Costs::new(items, actual);

        // Two under its parent aren't enough; the five under the top item are: 1, 1, 2, 3, 10.
        let estimate = costs.estimate(item).unwrap();
        assert_eq!(estimate.ancestor, Some(top));
        assert_eq!(estimate.neighbours, 5);
        assert_eq!(estimate.usd, 2.0);
        assert_eq!(estimate.mean_usd, 17.0 / 5.0);

        // A top-level item has no ancestor: the whole graph's median.
        let alone = costs.estimate(elsewhere[0]).unwrap();
        assert_eq!(
            (alone.ancestor, alone.neighbours, alone.usd),
            (None, 14, 50.0)
        );
    }

    #[test]
    fn the_spread_holds_half_the_items_around_their_estimates() {
        let items = ids(11);
        let actual = items
            .iter()
            .zip([1.0, 2.0, 2.0, 4.0, 4.0, 4.0, 4.0, 4.0, 8.0, 8.0, 16.0])
            .map(|(id, c)| (*id, c))
            .collect();
        let costs = Costs::new(items.iter().map(|id| (*id, None)), actual);
        // Each is estimated at 4 from the others; the factors are 4, 2, 2, 1 ×5, 2, 2, 4.
        assert_eq!(costs.spread(), Some(2.0));
        assert_eq!(costs.estimate(items[0]).unwrap().usd, 4.0);
    }
}
