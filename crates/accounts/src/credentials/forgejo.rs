//! A Forgejo's access token as one of a user's credentials (ADR 40): what they say of it when they add it, checked,
//! and what it reaches.

use anyhow::Context;
use chrono::Utc;
use serde_json::{Map, Value, json};
use sloppod_contracts::forge::{RepoName, is_hosted};
use sloppod_contracts::{BOT_ACCOUNT, PERSONAL_ACCOUNT, find_repo, same_repo};
use sloppod_forgejo::Forgejo;

use super::{CredentialRow, Credentials, FORGEJO, Invalid, listed_names};

/// The host of the Forgejo a user names by its address or its host, as it's stored: lowercase, and one a repository's
/// name can start with ([`RepoName`]), so not GitHub's, an address, or one with a port.
fn host_named(given: &str) -> Result<String, String> {
    let (scheme, rest) = match given.split_once("://") {
        Some((scheme, rest)) => (scheme.to_ascii_lowercase(), rest),
        None => ("https".to_owned(), given),
    };
    if scheme != "https" {
        return Err(
            "a Forgejo is reached over https, e.g. https://git.example.com: a token sent over anything else could be read on the way".into(),
        );
    }
    let host = rest.strip_suffix('/').unwrap_or(rest).to_ascii_lowercase();
    let example = format!("{host}/o/r");
    match RepoName::parse(&example) {
        Some(RepoName {
            host: Some(parsed), ..
        }) if parsed == host => Ok(host),
        _ => Err(format!(
            "{given:?} isn't a Forgejo's address: give its host alone, e.g. https://git.example.com, without a \
             username, port or path, and not GitHub's"
        )),
    }
}

/// The repositories a user says a token reaches, as whole names on `host`: each `owner/name`, or a whole name there.
fn repositories_named(config: &Map<String, Value>, host: &str) -> Result<Vec<String>, String> {
    let mut repos: Vec<String> = Vec::new();
    for given in listed_names(config, "repositories") {
        let hosted = match RepoName::parse(&given) {
            Some(RepoName {
                host: Some(of),
                path,
            }) => {
                if !of.eq_ignore_ascii_case(host) {
                    return Err(format!(
                        "{given} is on {of}, not {host}, which the token is for"
                    ));
                }
                format!("{host}/{path}")
            }
            _ => format!("{host}/{given}"),
        };
        if !is_hosted(&hosted) {
            return Err(format!("{given:?} isn't a repository's owner/name"));
        }
        if find_repo(&repos, &hosted).is_none() {
            repos.push(hosted);
        }
    }
    Ok(repos)
}

/// The repository on the token's own Forgejo that it reaches and is `wanted`, as the Forgejo names it: one of `listed`
/// (its `repositories` or `writable`), or, when it reaches more than were listed and `wanted` isn't among those that
/// were, any on that host, which the Forgejo then decides on when it's used.
fn reaches_as_listed(row: &CredentialRow, wanted: &str, listed: &str) -> Option<String> {
    let of = row.config("host")?;
    let RepoName {
        host: Some(host),
        path,
    } = RepoName::parse(wanted)?
    else {
        return None;
    };
    if !host.eq_ignore_ascii_case(of) {
        return None;
    }
    let named = |key: &str| {
        row.config[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .find(|repo| same_repo(repo, wanted))
            .map(str::to_owned)
    };
    named(listed).or_else(|| {
        let more = row.config["more_repositories"].as_bool() == Some(true);
        (more && named("repositories").is_none()).then(|| format!("{of}/{path}"))
    })
}

/// The repository a `forgejo` token reaches that's `wanted`.
pub(super) fn reaches(row: &CredentialRow, wanted: &str) -> Option<String> {
    reaches_as_listed(row, wanted, "repositories")
}

/// Whether reading a token's reach again could find it reaching `wanted`: only one on its own Forgejo, and where the
/// user named its repositories, one of those.
pub(super) fn could_reach(row: &CredentialRow, wanted: &str) -> bool {
    let its_own = RepoName::parse(wanted)
        .and_then(|repo| repo.host)
        .zip(row.config("host"))
        .is_some_and(|(host, of)| host.eq_ignore_ascii_case(of));
    its_own && (row.config["listed"].as_bool() != Some(true) || reaches(row, wanted).is_some())
}

/// The repository a bot's `forgejo` token can push to that's `wanted`: what a session uses unless told otherwise
/// (ADR 40). Never one through a person's token, which is always asked for (ADR 29). An upper bound: the Forgejo may
/// report what the account can do rather than the token, and then refuses the push itself.
pub fn bot_pushes(row: &CredentialRow, wanted: &str) -> Option<String> {
    if !is_bots(row) {
        return None;
    }
    reaches_as_listed(row, wanted, "writable")
}

/// Whether a credential is a `forgejo` token of a bot's account.
fn is_bots(row: &CredentialRow) -> bool {
    row.kind == FORGEJO && row.config("account") == Some(BOT_ACCOUNT)
}

impl CredentialRow {
    /// Whether it's a token that has a session act as a person (ADR 29): a GitHub token always, a Forgejo's unless the
    /// user said it's a bot's.
    pub fn is_persons(&self) -> bool {
        self.is_repository_token() && !is_bots(self)
    }

    /// What it is, for messages: `GitHub token` or `Forgejo token`.
    pub fn token_words(&self) -> &'static str {
        if self.kind == FORGEJO {
            "Forgejo token"
        } else {
            "GitHub token"
        }
    }

    /// The fields of a repository grant that has a session act with this token (ADR 29, ADR 40): its id, whose it is,
    /// and for a Forgejo's, whether that's a bot or a person. Every grant naming a token gets them here.
    pub fn acting_params(&self) -> Value {
        let mut params = json!({
            "credential": self.id.to_string(),
            "as": self.config("login").unwrap_or_default(),
        });
        if self.kind == FORGEJO {
            params["account"] = json!(if is_bots(self) {
                BOT_ACCOUNT
            } else {
                PERSONAL_ACCOUNT
            });
        }
        params
    }
}

impl Credentials {
    /// Where a Forgejo's requests go.
    pub(super) fn forgejo_base(&self, host: &str) -> String {
        self.forgejo_base
            .clone()
            .unwrap_or_else(|| format!("https://{host}"))
    }

    /// The config of a `forgejo` credential as stored: from what the user gives (`url` or `host`, `account`, and
    /// optionally `login` and `repositories`), or from a stored one, whose `listed` says whether they gave those.
    pub(super) async fn inspect_forgejo(
        &self,
        config: &Map<String, Value>,
        token: &str,
    ) -> anyhow::Result<Result<Value, Invalid>> {
        let text = |key: &str| {
            config
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())
        };
        let host = match (text("url").map(host_named), text("host").map(host_named)) {
            (None, None) => {
                return Ok(Err(Invalid(
                    "a Forgejo needs its address, e.g. https://git.example.com".into(),
                )));
            }
            (Some(Err(why)), _) | (_, Some(Err(why))) => return Ok(Err(Invalid(why))),
            (Some(Ok(url)), Some(Ok(host))) if url != host => {
                return Ok(Err(Invalid(format!(
                    "`url` names {url} and `host` {host}; give one of them"
                ))));
            }
            (Some(Ok(host)), _) | (None, Some(Ok(host))) => host,
        };
        let account = match text("account") {
            Some(account @ (BOT_ACCOUNT | PERSONAL_ACCOUNT)) => account,
            _ => {
                return Ok(Err(Invalid(format!(
                    "say whose account the token is of: `account` is \"{BOT_ACCOUNT}\" (one made for sloppod, which \
                     sessions may use unless told otherwise) or \"{PERSONAL_ACCOUNT}\" (your own, which a session acts \
                     with only where you say so)"
                ))));
            }
        };
        if token.chars().any(|c| !c.is_ascii_graphic()) {
            return Ok(Err(Invalid(
                "an access token has no spaces or other such characters in it; paste the token alone".into(),
            )));
        }
        // Read from the Forgejo when the token was added, not said by the user: read again.
        let derived = config.get("listed").and_then(Value::as_bool) == Some(false);
        let (login, repositories) = if derived {
            (None, Vec::new())
        } else {
            match repositories_named(config, &host) {
                Ok(repositories) => (text("login"), repositories),
                Err(why) => return Ok(Err(Invalid(why))),
            }
        };
        if login.is_none() && !repositories.is_empty() {
            return Ok(Err(Invalid(
                "say whose token it is too (`login`): one made for specific repositories can't be asked".into(),
            )));
        }
        let found = Forgejo::inspect(
            &self.forgejo_base(&host),
            &host,
            token,
            login,
            &repositories,
        )
        .await
        .with_context(|| format!("asking {host} about the token"))?;
        Ok(match found {
            Ok(found) => Ok(json!({
                "host": host,
                "account": account,
                "login": found.login,
                "user_id": found.user_id,
                "version": found.version,
                "repositories": found.repositories,
                "writable": found.writable,
                "more_repositories": found.more_repositories,
                "listed": !repositories.is_empty(),
                "checked_at": Utc::now().to_rfc3339(),
            })),
            Err(why) => Err(Invalid(why)),
        })
    }

    /// Every repository the owner's bots can push to on a Forgejo, as last read: what new sessions are offered beside
    /// the GitHub App's.
    pub async fn bot_repos(&self, owner: &str) -> sqlx::Result<Vec<String>> {
        let mut repos: Vec<String> = Vec::new();
        for token in self.repository_tokens(owner).await? {
            for repo in token.config["writable"].as_array().into_iter().flatten() {
                if let Some(repo) = repo.as_str().and_then(|repo| bot_pushes(&token, repo))
                    && find_repo(&repos, &repo).is_none()
                {
                    repos.push(repo);
                }
            }
        }
        Ok(repos)
    }

    /// The first of the owner's bots' tokens that can push to `wanted` on a Forgejo, with the repository as it's named
    /// there: what a session acts on it with when nobody named a credential, as it does with the GitHub App on GitHub.
    /// Tokens that can't, as last read, are read again first ([`Credentials::reaching`]).
    pub async fn bot_pushing(
        &self,
        owner: &str,
        wanted: &str,
    ) -> sqlx::Result<Option<(CredentialRow, String)>> {
        let mut tokens = self.repository_tokens(owner).await?;
        tokens.retain(is_bots);
        for token in &tokens {
            if let Some(repo) = bot_pushes(token, wanted) {
                return Ok(Some((token.clone(), repo)));
            }
        }
        for token in tokens {
            if let (token, Some(repo)) = self.reaching_by(token, wanted, bot_pushes).await {
                return Ok(Some((token, repo)));
            }
        }
        Ok(None)
    }
}

#[cfg(any(test, feature = "test-util"))]
impl Credentials {
    /// Sends every Forgejo's requests to `base` in place of `https://<host>`: a fake one.
    pub fn with_forgejo_base(mut self, base: String) -> Self {
        self.forgejo_base = Some(base);
        self
    }

    /// Stores `client` as one of the owner's `forgejo` tokens, with `config` (its `host` and `login` are the client's),
    /// without asking the Forgejo, and returns its id.
    pub async fn add_forgejo_client(
        &self,
        owner: &str,
        mut config: Value,
        client: Forgejo,
    ) -> uuid::Uuid {
        config["host"] = json!(client.host());
        config["login"] = json!(client.login());
        let id = self.add_row(owner, FORGEJO, config).await;
        self.forgejo
            .lock()
            .await
            .insert(id, (Vec::new(), std::sync::Arc::new(client)));
        id
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::extract::{Path, State};
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::get;
    use axum::{Json, Router};
    use sloppod_protocol::api::NewCredential;
    use sqlx::PgPool;

    use super::super::tests::credentials;
    use super::super::{NotReplaced, rejected, token_reaches};
    use super::*;

    const HOST: &str = "git.example.com";

    /// A repository's `owner/name` and whether tokens can push to it.
    type Repos = Arc<Mutex<Vec<(&'static str, bool)>>>;

    fn shown(name: &str, push: bool) -> Value {
        json!({"full_name": name, "permissions": {"admin": false, "push": push, "pull": true}})
    }

    /// Whose token a request carries (`<login>-<anything>`), and whether it's limited to repositories.
    fn caller(headers: &HeaderMap) -> Option<(String, bool)> {
        let token = headers.get("authorization")?.to_str().ok()?;
        let token = token.strip_prefix("token ")?;
        let (login, rest) = token.split_once('-')?;
        ["ada", "helper"]
            .contains(&login)
            .then(|| (login.to_owned(), rest.starts_with("limited")))
    }

    fn account(login: &str) -> Value {
        let id = if login == "ada" { 1 } else { 2 };
        json!({"login": login, "id": id, "full_name": "", "email": format!("{login}@noreply.{HOST}")})
    }

    /// A Forgejo with `repos`, and where it is.
    async fn forgejo(repos: Repos) -> String {
        async fn user(headers: HeaderMap) -> axum::response::Response {
            match caller(&headers) {
                None => StatusCode::UNAUTHORIZED.into_response(),
                Some((_, true)) => StatusCode::FORBIDDEN.into_response(),
                Some((login, false)) => Json(account(&login)).into_response(),
            }
        }
        async fn listed(
            State(repos): State<Repos>,
            headers: HeaderMap,
        ) -> axum::response::Response {
            match caller(&headers) {
                Some((_, false)) => {
                    let repos = repos.lock().unwrap();
                    let all: Vec<Value> = repos.iter().map(|(n, push)| shown(n, *push)).collect();
                    ([("x-total-count", all.len().to_string())], Json(all)).into_response()
                }
                _ => StatusCode::FORBIDDEN.into_response(),
            }
        }
        async fn one(
            State(repos): State<Repos>,
            Path((owner, name)): Path<(String, String)>,
            headers: HeaderMap,
        ) -> axum::response::Response {
            if caller(&headers).is_none() {
                return StatusCode::UNAUTHORIZED.into_response();
            }
            let wanted = format!("{owner}/{name}");
            match repos
                .lock()
                .unwrap()
                .iter()
                .find(|(n, _)| same_repo(n, &wanted))
            {
                Some((name, push)) => Json(shown(name, *push)).into_response(),
                None => StatusCode::NOT_FOUND.into_response(),
            }
        }
        let api = Router::new()
            .route(
                "/version",
                get(|| async { Json(json!({"version": "17.0.4+gitea-1.22.0"})) }),
            )
            .route("/user", get(user))
            .route("/user/repos", get(listed))
            .route(
                "/users/{login}",
                get(
                    |Path(login): Path<String>| async move { Json(account(&login.to_lowercase())) },
                ),
            )
            .route("/repos/{owner}/{name}", get(one))
            .with_state(repos);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().nest("/api/v1", api);
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        base
    }

    async fn world(db: &PgPool, repos: &[(&'static str, bool)]) -> (Credentials, Repos) {
        let repos: Repos = Arc::new(Mutex::new(repos.to_vec()));
        let base = forgejo(repos.clone()).await;
        let credentials = credentials(db.clone()).await.with_forgejo_base(base);
        (credentials, repos)
    }

    fn new(name: &str, config: Value, secret: &str) -> NewCredential {
        NewCredential {
            kind: FORGEJO.into(),
            name: name.into(),
            config: config.as_object().unwrap().clone(),
            secret: secret.into(),
        }
    }

    async fn add(
        credentials: &Credentials,
        name: &str,
        config: Value,
        secret: &str,
    ) -> CredentialRow {
        credentials
            .create("dev", new(name, config, secret))
            .await
            .unwrap()
            .unwrap()
    }

    /// As if the token was last read five minutes ago.
    async fn read_a_while_ago(db: &PgPool, token: &CredentialRow) {
        sqlx::query("update credentials set config = config || jsonb_build_object('checked_at', $2::text) where id = $1")
            .bind(token.id)
            .bind((Utc::now() - chrono::TimeDelta::minutes(5)).to_rfc3339())
            .execute(db)
            .await
            .unwrap();
    }

    #[test]
    fn a_forgejo_is_named_by_its_host_alone() {
        for given in [
            "https://git.example.com",
            "https://Git.Example.com/",
            "HTTPS://git.example.com",
            "git.example.com",
        ] {
            assert_eq!(host_named(given).as_deref(), Ok(HOST), "{given}");
        }
        for refused in [
            "http://git.example.com",
            "ssh://git.example.com",
            "https://bot:pw@git.example.com",
            "https://bot@git.example.com",
            "https://git.example.com:3000",
            "https://git.example.com:443",
            "https://git.example.com/forgejo",
            "https://git.example.com//",
            "https://git.example.com?x=1",
            "https://git.example.com#x",
            "https://git.example.com.",
            "https://github.com",
            "https://www.github.com",
            "api.github.com",
            "localhost",
            "10.0.0.1",
            "https://[::1]",
            "https://",
            "",
        ] {
            assert!(host_named(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn repositories_are_the_tokens_own_hosts() {
        let named = |repos: Value| {
            let config = json!({"repositories": repos});
            repositories_named(config.as_object().unwrap(), HOST)
        };
        assert_eq!(
            named(json!("o/r, git.example.com/O/R some_one/x")).unwrap(),
            ["git.example.com/o/r", "git.example.com/some_one/x"]
        );
        assert_eq!(
            named(json!(["Git.Example.com/o/r"])).unwrap(),
            ["git.example.com/o/r"]
        );
        assert!(named(json!([])).unwrap().is_empty());
        for refused in [
            "git.other.com/o/r",
            "github.com/o/r",
            "r",
            "o/r/pulls",
            "https://git.example.com/o/r",
        ] {
            assert!(named(json!([refused])).is_err(), "{refused}");
        }
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_token_is_kept_with_what_the_user_says_of_it(db: PgPool) {
        let (credentials, _) = world(&db, &[("o/r", true), ("o/read", false)]).await;
        let bot = add(
            &credentials,
            "bot",
            json!({"url": "https://Git.example.com", "account": "bot"}),
            "helper-all",
        )
        .await;
        let mut config = bot.config.clone();
        assert!(
            config
                .as_object_mut()
                .unwrap()
                .remove("checked_at")
                .is_some()
        );
        assert_eq!(
            config,
            json!({
                "host": HOST, "account": "bot", "login": "helper", "user_id": 2, "version": "17.0.4+gitea-1.22.0",
                "repositories": ["git.example.com/o/r", "git.example.com/o/read"],
                "writable": ["git.example.com/o/r"], "more_repositories": false, "listed": false,
            })
        );
        let mine = add(
            &credentials,
            "mine",
            json!({"host": HOST, "account": "personal", "login": "Ada", "repositories": "o/r"}),
            "ada-limited",
        )
        .await;
        assert_eq!(mine.config["login"], "ada");
        assert_eq!(mine.config["listed"], true);
        assert_eq!(mine.config["repositories"], json!(["git.example.com/o/r"]));
        assert!(mine.is_persons() && !bot.is_persons());

        for (config, secret, why) in [
            (json!({"account": "bot"}), "helper-all", "address"),
            (json!({"host": HOST}), "helper-all", "whose account"),
            (
                json!({"host": HOST, "account": "mine"}),
                "helper-all",
                "whose account",
            ),
            (
                json!({"url": "https://github.com", "account": "bot"}),
                "helper-all",
                "not GitHub's",
            ),
            (
                json!({"url": "http://git.example.com", "account": "bot"}),
                "helper-all",
                "over https",
            ),
            (
                json!({"url": "https://git.example.com", "host": "git.other.com", "account": "bot"}),
                "helper-all",
                "one of them",
            ),
            (
                json!({"host": HOST, "account": "bot"}),
                "helper all",
                "paste the token alone",
            ),
            (
                json!({"host": HOST, "account": "bot"}),
                "nobody-all",
                "refused the token",
            ),
            (
                json!({"host": HOST, "account": "bot"}),
                "helper-limited",
                "chosen repositories",
            ),
            (
                json!({"host": HOST, "account": "bot", "repositories": ["o/r"]}),
                "helper-limited",
                "`login`",
            ),
            (
                json!({"host": HOST, "account": "bot", "login": "helper", "repositories": ["o/gone"]}),
                "helper-limited",
                "o/gone",
            ),
        ] {
            let refused = credentials
                .create("dev", new("another", config, secret))
                .await
                .unwrap()
                .unwrap_err();
            assert!(refused.0.contains(why), "{}", refused.0);
        }
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_token_is_used_only_on_its_own_host_and_a_persons_only_when_named(db: PgPool) {
        let (credentials, _) = world(&db, &[("o/r", true), ("o/read", false)]).await;
        let mine = add(
            &credentials,
            "mine",
            json!({"host": HOST, "account": "personal"}),
            "ada-all",
        )
        .await;
        let on = |repo: &str| format!("{HOST}/{repo}");
        // Hers reaches it, and still nothing is picked for a session that names no token.
        assert_eq!(token_reaches(&mine, &on("O/R")), Some(on("o/r")));
        assert!(bot_pushes(&mine, &on("o/r")).is_none());
        assert!(
            credentials
                .bot_pushing("dev", &on("o/r"))
                .await
                .unwrap()
                .is_none()
        );
        assert!(credentials.bot_repos("dev").await.unwrap().is_empty());

        let bot = add(
            &credentials,
            "bot",
            json!({"host": HOST, "account": "bot"}),
            "helper-all",
        )
        .await;
        let (picked, repo) = credentials
            .bot_pushing("dev", &on("O/R"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!((picked.id, repo), (bot.id, on("o/r")));
        assert_eq!(credentials.bot_repos("dev").await.unwrap(), [on("o/r")]);
        assert!(
            credentials
                .bot_pushing("dev", &on("o/read"))
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            credentials
                .bot_pushing("other", &on("o/r"))
                .await
                .unwrap()
                .is_none()
        );

        // The same name on another host, or on GitHub, is another repository, however much the token reaches.
        let mut more = bot.clone();
        more.config["more_repositories"] = json!(true);
        assert_eq!(
            token_reaches(&more, "Git.Example.com/o/new"),
            Some(on("o/new"))
        );
        assert_eq!(bot_pushes(&more, &on("o/new")), Some(on("o/new")));
        assert_eq!(
            bot_pushes(&more, &on("o/read")),
            None,
            "listed, and not to push to"
        );
        for token in [&bot, &more] {
            for other in [
                "git.other.com/o/r",
                "o/r",
                "github.com/o/r",
                "git.example.com/o/r/x",
            ] {
                assert_eq!(token_reaches(token, other), None, "{other}");
                assert_eq!(bot_pushes(token, other), None, "{other}");
            }
        }

        // What acts on GitHub never gets one, nor a Forgejo a GitHub token or another host's.
        let id = bot.id.to_string();
        assert!(credentials.github_user("dev", &id).await.unwrap().is_none());
        assert!(credentials.github_as("dev", Some(&id)).await.is_err());
        assert!(
            credentials
                .forge_for("dev", "o/r", Some(&id))
                .await
                .is_err()
        );
        assert!(
            credentials
                .forge_for("dev", "git.other.com/o/r", Some(&id))
                .await
                .is_err()
        );
        assert!(
            credentials
                .forge_for("dev", &on("o/r"), None)
                .await
                .is_err()
        );
        assert!(
            credentials
                .forge_for("other", &on("o/r"), Some(&id))
                .await
                .is_err()
        );
        assert!(
            credentials
                .forge_for("dev", &on("o/r"), Some(&id))
                .await
                .is_ok()
        );

        assert_eq!(
            bot.acting_params(),
            json!({"credential": id, "as": "helper", "account": "bot"})
        );
        assert_eq!(mine.acting_params()["account"], "personal");
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_tokens_reach_is_read_again(db: PgPool) {
        let (credentials, repos) = world(&db, &[("o/r", false), ("o/x", true)]).await;
        let bot = add(
            &credentials,
            "bot",
            json!({"host": HOST, "account": "bot"}),
            "helper-all",
        )
        .await;
        let named = add(
            &credentials,
            "named",
            json!({"host": HOST, "account": "personal", "login": "ada", "repositories": ["o/x"]}),
            "ada-limited",
        )
        .await;
        // Given to the bot since: read for the repository it reached already, and for a new one.
        *repos.lock().unwrap() = vec![("o/r", true), ("o/x", true), ("o/new", true)];
        assert!(
            credentials
                .bot_pushing("dev", "git.example.com/o/r")
                .await
                .unwrap()
                .is_none(),
            "just read"
        );
        read_a_while_ago(&db, &bot).await;
        let (fresh, _) = credentials
            .bot_pushing("dev", "git.example.com/o/r")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fresh.id, bot.id);
        assert_eq!(fresh.config["account"], "bot");
        assert!(token_reaches(&fresh, "git.example.com/o/new").is_some());

        // One whose repositories the user named reaches those only, and is asked about those again.
        let again = credentials
            .refresh_repository_token("dev", named.id, None)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(again.config["repositories"], json!(["git.example.com/o/x"]));
        read_a_while_ago(&db, &named).await;
        let (_, reached) = credentials.reaching(again, "git.example.com/o/new").await;
        assert_eq!(reached, None);
        // They name another, without giving the token again; one it can't see leaves it as it was, and in good standing.
        let more = credentials
            .refresh_repository_token("dev", named.id, Some(json!("o/x o/new")))
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(token_reaches(&more, "git.example.com/o/new").is_some());
        let refused = credentials
            .refresh_repository_token("dev", named.id, Some(json!(["o/gone"])))
            .await
            .unwrap()
            .unwrap();
        assert!(refused.is_err());
        let kept = credentials.get("dev", named.id).await.unwrap().unwrap();
        assert_eq!(kept.config["repositories"], more.config["repositories"]);
        assert!(rejected(&kept).is_none());
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_new_token_is_the_same_accounts(db: PgPool) {
        let (credentials, _) = world(&db, &[("o/r", true), ("o/new", true)]).await;
        let bot = add(
            &credentials,
            "bot",
            json!({"host": HOST, "account": "bot"}),
            "helper-all",
        )
        .await;
        let replace = async |secret: &str, repositories: Option<Value>| {
            credentials
                .replace_secret("dev", bot.id, secret, false, repositories)
                .await
                .unwrap()
                .unwrap()
        };
        let Err(NotReplaced::Invalid(other)) = replace("ada-all", None).await else {
            panic!("another account's token was taken");
        };
        assert!(
            other.0.contains("another Forgejo user's (ada)"),
            "{}",
            other.0
        );
        let renewed = replace("helper-renewed", None).await.unwrap();
        assert_eq!(renewed.config["account"], "bot");
        assert_eq!(renewed.config["listed"], false);
        assert_eq!(credentials.reveal(&renewed).unwrap(), "helper-renewed");
        // One made for chosen repositories comes with them.
        assert!(replace("helper-limited", None).await.is_err());
        let narrowed = replace("helper-limited", Some(json!(["o/new"])))
            .await
            .unwrap();
        assert_eq!(narrowed.config["listed"], true);
        assert_eq!(
            narrowed.config["repositories"],
            json!(["git.example.com/o/new"])
        );
        assert_eq!(narrowed.config["account"], "bot");
    }
}
