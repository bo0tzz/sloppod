//! What a token is: whose, what it reaches, and which commits made with it are by.

use anyhow::Context;
use futures::{StreamExt, TryStreamExt};
use reqwest::{Method, StatusCode};
use serde_json::Value;
use sloppod_contracts::forge::RepoName;
use sloppod_contracts::same_repo;
use sloppod_protocol::link::GitIdentity;

use crate::http::{AT_ONCE, Ask, plain, segment};
use crate::{Forgejo, is_host, is_login};

/// How many pages of a token's repositories are listed.
const MAX_LISTED_PAGES: usize = 10;
/// How many repositories a user can name for one token.
const MAX_NAMED: usize = 500;

/// What a token is found to be when it's added or read again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenInfo {
    pub login: String,
    pub user_id: Option<u64>,
    /// Whole names (`host/owner/name`), as the Forgejo spells them.
    pub repositories: Vec<String>,
    /// Those of them the token can push to.
    pub writable: Vec<String>,
    /// It reaches more than were listed.
    pub more_repositories: bool,
    pub version: String,
}

/// An answer, or the Forgejo's no with a reason for the user.
type Found<T> = anyhow::Result<Result<T, String>>;

macro_rules! or_refuse {
    ($found:expr) => {
        match $found {
            Ok(found) => found,
            Err(why) => return Ok(Err(why)),
        }
    };
}

impl Forgejo {
    /// Who commits made as this account are by: by its noreply address, which the Forgejo attributes to it, never the
    /// one it may keep private.
    pub async fn identity(&self) -> anyhow::Result<GitIdentity> {
        self.identity
            .get_or_try_init(|| async {
                let own = self.get("/user", &[]).await?;
                let own: Option<Value> = match own.status {
                    // A token limited to repositories can't read whose it is.
                    StatusCode::FORBIDDEN => None,
                    _ => Some(own.ok()?.json()?),
                };
                let login = own
                    .as_ref()
                    .and_then(|user| user["login"].as_str())
                    .unwrap_or(&self.login)
                    .to_owned();
                // Read as nobody, it has the noreply address whatever the account shows to others.
                let public = self.public_user(&login).await?;
                let name = [&own, &public]
                    .into_iter()
                    .flatten()
                    .filter_map(|user| user["full_name"].as_str())
                    .map(git_safe)
                    .find(|name| !name.is_empty())
                    .unwrap_or_else(|| login.clone());
                let email = public
                    .as_ref()
                    .and_then(|user| user["email"].as_str())
                    .filter(|email| {
                        email
                            .to_ascii_lowercase()
                            .starts_with(&format!("{}@", login.to_ascii_lowercase()))
                            && email.contains("@noreply")
                            && git_safe(email) == **email
                    })
                    .map_or_else(
                        || format!("{}@noreply.{}", login.to_ascii_lowercase(), self.host),
                        str::to_owned,
                    );
                Ok(GitIdentity { name, email })
            })
            .await
            .cloned()
    }

    /// An account as everybody sees it; none when the Forgejo doesn't show it to them.
    async fn public_user(&self, login: &str) -> anyhow::Result<Option<Value>> {
        let ask = Ask {
            anonymous: true,
            ..Ask::default()
        };
        let path = format!("/users/{}", segment(login));
        let answer = self.ask(Method::GET, &path, ask).await?;
        if answer.status.is_success() {
            answer.json().map(Some)
        } else if answer.status.is_server_error() {
            Err(answer.refusal())
        } else {
            Ok(None)
        }
    }

    /// Asks what `token` is. `Ok(Err(_))` is the Forgejo refusing it, or not being one, with a reason for the user.
    /// A token limited to repositories can't read whose it is or list what it reaches, so `login` and `repositories`
    /// (`owner/name` or whole names) are what the user says of them, each repository checked; with neither, both are
    /// read from the Forgejo. A token that can say whose it is has the last word on that, and one whose repositories
    /// were named has those only.
    pub async fn inspect(
        base: &str,
        host: &str,
        token: &str,
        login: Option<&str>,
        repositories: &[String],
    ) -> Found<TokenInfo> {
        if !is_host(host) {
            return Ok(Err(format!(
                "{host:?} isn't an address a Forgejo can have here: give its name alone, such as git.example.com"
            )));
        }
        let login = login.map(str::trim).filter(|login| !login.is_empty());
        if let Some(login) = login
            && !is_login(login)
        {
            return Ok(Err(format!("{login:?} isn't a username on a Forgejo")));
        }
        let forgejo = match Self::with_base(base, host, token.to_owned(), String::new()) {
            Ok(forgejo) => forgejo,
            Err(e) => return Ok(Err(format!("{e:#}"))),
        };
        let version = or_refuse!(forgejo.version().await?);
        let user = forgejo.get("/user", &[]).await?;
        let own: Option<Value> = match user.status {
            StatusCode::UNAUTHORIZED => {
                return Ok(Err(format!(
                    "{host} refused the token: it's wrong, expired or revoked"
                )));
            }
            StatusCode::FORBIDDEN => None,
            _ => Some(user.ok()?.json()?),
        };
        let (login, user_id) = match (&own, login) {
            (Some(user), given) => {
                let own = user["login"].as_str().context("/user has no login")?;
                if let Some(given) = given.filter(|given| !given.eq_ignore_ascii_case(own)) {
                    return Ok(Err(format!("the token is {own}'s, not {given}'s")));
                }
                (own.to_owned(), user["id"].as_u64())
            }
            (None, Some(given)) if !repositories.is_empty() => {
                match forgejo.public_user(given).await? {
                    Some(user) => (
                        user["login"].as_str().unwrap_or(given).to_owned(),
                        user["id"].as_u64(),
                    ),
                    None => (given.to_owned(), None),
                }
            }
            (None, given) => {
                let missing = match given {
                    None if repositories.is_empty() => {
                        "give the username it's of and name its repositories"
                    }
                    None => "give the username it's of",
                    Some(_) => "name its repositories",
                };
                return Ok(Err(format!(
                    "the token can't read whose it is or list what it reaches, as one made for chosen repositories \
                     can't: {missing}"
                )));
            }
        };
        let (found, more_repositories) = if repositories.is_empty() {
            forgejo.reached().await?
        } else {
            (or_refuse!(forgejo.named(repositories).await?), false)
        };
        let writable = found
            .iter()
            .filter(|(_, push)| *push)
            .map(|(name, _)| name.clone())
            .collect();
        Ok(Ok(TokenInfo {
            login,
            user_id,
            repositories: found.into_iter().map(|(name, _)| name).collect(),
            writable,
            more_repositories,
            version,
        }))
    }

    /// Its version, asked without the token first: what isn't a Forgejo doesn't get to see it.
    async fn version(&self) -> Found<String> {
        let no = |what: &str| {
            Ok(Err(format!(
                "{} doesn't answer as a Forgejo: {what}",
                self.host
            )))
        };
        let ask = Ask {
            anonymous: true,
            ..Ask::default()
        };
        let mut answer = self.ask(Method::GET, "/version", ask).await?;
        // One that shows nothing to who isn't signed in.
        if matches!(
            answer.status,
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        ) {
            answer = self.get("/version", &[]).await?;
            if answer.status == StatusCode::UNAUTHORIZED {
                return Ok(Err(format!(
                    "{} refused the token: it's wrong, expired or revoked",
                    self.host
                )));
            }
        }
        if answer.status.is_server_error() {
            return Err(answer.refusal());
        }
        if !answer.status.is_success() {
            return no(&format!("its version is answered with {}", answer.status));
        }
        let version = answer.json::<Value>().unwrap_or_default();
        match version["version"].as_str() {
            // Forgejo's says which Gitea its API is compatible with.
            Some(version) if version.contains("+gitea-") => {
                Ok(Ok(version.chars().take(100).collect()))
            }
            Some(version) => no(&format!(
                "it says it's version {}, as a Gitea would",
                version.chars().take(100).collect::<String>()
            )),
            None => no("it doesn't say its version"),
        }
    }

    /// A repository's whole name as the Forgejo spells it, and whether the token's account can push to it.
    fn reach(&self, repo: &Value) -> Option<(String, bool)> {
        let name = format!("{}/{}", self.host, repo["full_name"].as_str()?);
        RepoName::parse(&name)?;
        Some((name, repo["permissions"]["push"].as_bool() == Some(true)))
    }

    /// The repositories the Forgejo lists for the token, and whether there are more.
    async fn reached(&self) -> anyhow::Result<(Vec<(String, bool)>, bool)> {
        let list = self
            .list("/user/repos", &[], MAX_LISTED_PAGES, plain)
            .await?;
        let found = list.items.iter().filter_map(|repo| self.reach(repo));
        Ok((found.collect(), !list.complete))
    }

    /// The repositories the user names, each asked for with the token.
    async fn named(&self, repositories: &[String]) -> Found<Vec<(String, bool)>> {
        let mut names: Vec<String> = Vec::new();
        for given in repositories {
            let given = given.trim();
            let whole = match RepoName::parse(given) {
                Some(RepoName { host: None, path }) => format!("{}/{path}", self.host),
                Some(_) if self.repo_name(given).is_ok() => given.to_owned(),
                Some(_) => return Ok(Err(format!("{given} isn't on {}", self.host))),
                None => {
                    return Ok(Err(format!(
                        "{given:?} isn't a repository's name: give owner/name"
                    )));
                }
            };
            if !names.iter().any(|name| same_repo(name, &whole)) {
                names.push(whole);
            }
        }
        if names.len() > MAX_NAMED {
            return Ok(Err(format!(
                "name at most {MAX_NAMED} repositories for one token"
            )));
        }
        let found: Vec<Result<(String, bool), String>> = futures::stream::iter(names)
            .map(|name| async move {
                let answer = self.get(&self.repo_path(&name, "")?, &[]).await?;
                anyhow::Ok(match answer.status {
                    StatusCode::UNAUTHORIZED => Err(format!(
                        "{} refused the token: it's wrong, expired or revoked",
                        self.host
                    )),
                    StatusCode::NOT_FOUND | StatusCode::FORBIDDEN => Err(format!(
                        "the token can't see {name}: check its name, and that the token was made for it"
                    )),
                    status if status.is_redirection() => {
                        Err(format!("{name} was renamed or moved: give the name it has now"))
                    }
                    _ => {
                        let repo: Value = answer.ok()?.json()?;
                        self.reach(&repo)
                            .filter(|(found, _)| same_repo(found, &name))
                            .ok_or_else(|| format!("{} answered with another repository than {name}", self.host))
                    }
                })
            })
            .buffered(AT_ONCE)
            .try_collect()
            .await?;
        Ok(found.into_iter().collect())
    }
}

/// A name as git takes it in a commit.
fn git_safe(text: &str) -> String {
    let kept: String = text
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '<' | '>'))
        .collect();
    kept.trim().to_owned()
}
