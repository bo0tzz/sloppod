use std::sync::Arc;

use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use base64::Engine;
use sloppod_contracts::{AgentAdapter, Skill, SkillFile};
use sloppod_protocol::api::SessionKind;
use sqlx::PgPool;
use uuid::Uuid;

use super::*;
use crate::adapter::{ClaudeCode, Codex};
use crate::db;

const SKILL_MD_TEXT: &str = "---\nname: ste80-humanizer\ndescription: |\n  Rewrite AI-sounding text so it reads\n  like a careful person wrote it.\nlicense: MIT\nmetadata:\n  version: \"4.1.0\"\n  author: \"Dodaios\"\n---\n\n# STE80 Humanizer\n";

fn file(path: &str, content: &str) -> SkillFile {
    SkillFile {
        path: path.into(),
        content: content.as_bytes().to_vec(),
        executable: false,
    }
}

fn skill_md(frontmatter: &str) -> SkillFile {
    file("SKILL.md", &format!("---\n{frontmatter}---\nBody\n"))
}

fn refused(files: Vec<SkillFile>, dir: Option<&str>) -> String {
    match validate(files, dir) {
        Err(SkillError::Invalid(message)) => message,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn a_skill_in_the_spec_s_format_is_taken() {
    let skill = validate(
        vec![
            file("references/rules.md", "rules"),
            file("SKILL.md", SKILL_MD_TEXT),
        ],
        Some("ste80-humanizer"),
    )
    .unwrap();
    assert_eq!(skill.name, "ste80-humanizer");
    assert_eq!(
        skill.description,
        "Rewrite AI-sounding text so it reads\nlike a careful person wrote it."
    );
    assert_eq!(skill.files[0].path, "SKILL.md", "sorted by path");
}

#[test]
fn skills_are_validated_by_the_spec_s_rules() {
    assert!(refused(vec![file("README.md", "x")], None).contains("SKILL.md"));
    assert!(refused(vec![file("SKILL.md", "# No frontmatter\n")], None).contains("frontmatter"));
    assert!(refused(vec![file("SKILL.md", "---\nname: x\n")], None).contains("closing"));
    assert!(
        refused(
            vec![skill_md("name: x\ndescription: d\nversion: 1\n")],
            None
        )
        .contains("version")
    );
    assert!(refused(vec![skill_md("name: PDF\ndescription: d\n")], None).contains("`PDF`"));
    assert!(refused(vec![skill_md("name: a--b\ndescription: d\n")], None).contains("`a--b`"));
    assert!(refused(vec![skill_md("description: d\n")], None).contains("no `name`"));
    assert!(refused(vec![skill_md("name: x\n")], None).contains("description"));
    let long = "d".repeat(1025);
    assert!(
        refused(
            vec![skill_md(&format!("name: x\ndescription: {long}\n"))],
            None
        )
        .contains("description")
    );
    assert!(
        refused(
            vec![skill_md("name: x\ndescription: d\nmetadata: flat\n")],
            None
        )
        .contains("metadata")
    );
    assert!(
        refused(
            vec![skill_md("name: x\ndescription: d\ncompatibility: \"\"\n")],
            None
        )
        .contains("compatibility")
    );
    assert!(
        refused(vec![skill_md("name: x\ndescription: d\n")], Some("y"))
            .contains("directory is `y`")
    );
    assert!(
        refused(
            vec![skill_md("name: x\ndescription: d\n"), file("../escape", "")],
            None
        )
        .contains("../escape")
    );
    assert!(refused(vec![file("SKILL.md", "---\n- a list\n---\n")], None).contains("mapping"));
    let big = SkillFile {
        path: "big.bin".into(),
        content: vec![0; MAX_SKILL_BYTES],
        executable: false,
    };
    assert!(refused(vec![skill_md("name: x\ndescription: d\n"), big], None).contains("MiB"));
}

/// A GitHub tarball of `files` (path, content, mode), all under one top directory as GitHub makes them, with a
/// symbolic link that isn't taken.
fn tarball(files: &[(&str, &str, u32)]) -> Vec<u8> {
    let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
        Vec::new(),
        flate2::Compression::default(),
    ));
    for (path, content, mode) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(content.len() as u64);
        header.set_mode(*mode);
        header.set_entry_type(tar::EntryType::Regular);
        builder
            .append_data(
                &mut header,
                format!("o-skills-abc/{path}"),
                content.as_bytes(),
            )
            .unwrap();
    }
    let mut link = tar::Header::new_gnu();
    link.set_entry_type(tar::EntryType::Symlink);
    link.set_size(0);
    builder
        .append_link(&mut link, "o-skills-abc/writing/escape", "/etc/passwd")
        .unwrap();
    builder.into_inner().unwrap().finish().unwrap()
}

const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

struct Fake {
    archive: Vec<u8>,
}

/// A GitHub API with `o/skills`, whose `main` is at [`COMMIT`], and a client for it.
async fn github(archive: Vec<u8>) -> Source {
    async fn commit(Path((_, _, reference)): Path<(String, String, String)>) -> Response {
        match reference.as_str() {
            "main" | COMMIT => COMMIT.into_response(),
            _ => StatusCode::NOT_FOUND.into_response(),
        }
    }
    async fn tarball(
        State(fake): State<Arc<Fake>>,
        Path((_, _, sha)): Path<(String, String, String)>,
    ) -> Response {
        assert_eq!(
            sha, COMMIT,
            "the archive is fetched at the commit, not the branch"
        );
        fake.archive.clone().into_response()
    }
    let router = Router::new()
        .route("/repos/{owner}/{name}/commits/{*reference}", get(commit))
        .route("/repos/{owner}/{name}/tarball/{sha}", get(tarball))
        .with_state(Arc::new(Fake { archive }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await });
    Source::GitHub(std::sync::Arc::new(
        GitHubApp::for_user_with_api(&api, "token".into(), "octo".into()).unwrap(),
    ))
}

fn writing_archive() -> Vec<u8> {
    tarball(&[
        ("README.md", "not the skill's", 0o644),
        (
            "writing/SKILL.md",
            "---\nname: writing\ndescription: Write plainly.\n---\n",
            0o644,
        ),
        ("writing/scripts/check.py", "print('ok')\n", 0o755),
        ("writing-extra/SKILL.md", "not under writing/", 0o644),
    ])
}

#[tokio::test]
async fn a_skill_is_fetched_from_its_directory_at_the_commit_its_reference_names() {
    let github = github(writing_archive()).await;
    let (source, skill) = fetch(&github, "o/skills", "/writing/", "main")
        .await
        .unwrap();
    assert_eq!(
        source,
        GitSource {
            repo: "o/skills".into(),
            path: "writing".into(),
            commit: COMMIT.into(),
        }
    );
    assert_eq!(skill.name, "writing");
    let files: Vec<(&str, bool)> = skill
        .files
        .iter()
        .map(|f| (f.path.as_str(), f.executable))
        .collect();
    assert_eq!(
        files,
        [("SKILL.md", false), ("scripts/check.py", true)],
        "only its directory's regular files, the script still executable"
    );
}

#[tokio::test]
async fn a_fetch_is_refused_for_what_isn_t_there_or_isn_t_a_skill() {
    let github = github(writing_archive()).await;
    let message = |r: SkillResult<(GitSource, Skill)>| match r {
        Err(SkillError::Invalid(message)) => message,
        other => panic!("expected a refusal, got {other:?}"),
    };
    assert!(message(fetch(&github, "o/skills", "writing", "nope").await).contains("`nope`"));
    assert!(message(fetch(&github, "o/skills", "missing", "main").await).contains("no files"));
    assert!(
        message(fetch(&github, "o/skills", "", "main").await).contains("SKILL.md"),
        "the root has no SKILL.md"
    );
    assert!(message(fetch(&github, "not a repo", "", "main").await).contains("owner/name"));
    assert!(message(fetch(&github, "o/skills", "../x", "main").await).contains("../x"));
}

/// A Forgejo on `git.example.com` with `o/skills`, whose `main` is at [`COMMIT`], and a client for it.
async fn forgejo(archive: Vec<u8>) -> Source {
    async fn branch(Path((_, _, branch)): Path<(String, String, String)>) -> Response {
        match branch.as_str() {
            "main" => axum::Json(serde_json::json!({"name": "main", "commit": {"id": COMMIT}}))
                .into_response(),
            _ => StatusCode::NOT_FOUND.into_response(),
        }
    }
    async fn commit(Path((_, _, sha)): Path<(String, String, String)>) -> Response {
        match sha.as_str() {
            COMMIT => axum::Json(serde_json::json!({"sha": COMMIT})).into_response(),
            _ => StatusCode::NOT_FOUND.into_response(),
        }
    }
    async fn archived(
        State(fake): State<Arc<Fake>>,
        Path((_, _, file)): Path<(String, String, String)>,
    ) -> Response {
        assert_eq!(
            file,
            format!("{COMMIT}.tar.gz"),
            "the archive is fetched at the commit"
        );
        fake.archive.clone().into_response()
    }
    let router = Router::new()
        .route(
            "/api/v1/repos/{owner}/{name}/branches/{branch}",
            get(branch),
        )
        .route(
            "/api/v1/repos/{owner}/{name}/git/commits/{sha}",
            get(commit),
        )
        .route("/api/v1/repos/{owner}/{name}/archive/{file}", get(archived))
        .with_state(Arc::new(Fake { archive }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await });
    Source::Forgejo(Arc::new(
        Forgejo::with_base(&base, "git.example.com", "token".into(), "bot".into()).unwrap(),
    ))
}

#[tokio::test]
async fn a_skill_is_fetched_from_a_forgejo() {
    let forgejo = forgejo(writing_archive()).await;
    let (source, skill) = fetch(&forgejo, "git.example.com/o/skills", "writing", "main")
        .await
        .unwrap();
    assert_eq!(
        source,
        GitSource {
            repo: "git.example.com/o/skills".into(),
            path: "writing".into(),
            commit: COMMIT.into(),
        }
    );
    assert_eq!(skill.name, "writing");
    let message = |r: SkillResult<(GitSource, Skill)>| match r {
        Err(SkillError::Invalid(message)) => message,
        other => panic!("expected a refusal, got {other:?}"),
    };
    assert!(
        message(fetch(&forgejo, "git.example.com/o/skills", "writing", "nope").await)
            .contains("Forgejo token")
    );
    assert!(
        message(fetch(&forgejo, "o/skills", "writing", "main").await)
            .contains("isn't on the forge"),
        "a GitHub repository isn't looked for on a Forgejo"
    );
    let github = github(writing_archive()).await;
    assert!(
        message(fetch(&github, "git.example.com/o/skills", "writing", "main").await)
            .contains("isn't on the forge")
    );
}

#[test]
fn a_diff_shows_what_an_update_changes() {
    let script = |content: &str, executable| SkillFile {
        path: "scripts/check.py".into(),
        content: content.as_bytes().to_vec(),
        executable,
    };
    let old = vec![
        file("SKILL.md", "one\ntwo\n"),
        script("print(1)\n", false),
        file("gone.md", "bye\n"),
        SkillFile {
            path: "logo.png".into(),
            content: vec![0xff, 0, 1],
            executable: false,
        },
    ];
    let new = vec![
        file("SKILL.md", "one\nthree\n"),
        script("print(1)\n", true),
        file("new.md", "hi\n"),
        SkillFile {
            path: "logo.png".into(),
            content: vec![0xff, 0, 1, 2],
            executable: false,
        },
    ];
    let changes = diff(&old, &new);
    type Summary<'a> = (&'a str, ChangeStatus, Option<Sizes>, Option<bool>);
    type Sizes = (Option<usize>, Option<usize>);
    let summary: Vec<Summary> = changes
        .iter()
        .map(|c| (c.path.as_str(), c.status, c.sizes, c.executable))
        .collect();
    assert_eq!(
        summary,
        [
            ("SKILL.md", ChangeStatus::Changed, None, None),
            ("gone.md", ChangeStatus::Removed, None, None),
            (
                "logo.png",
                ChangeStatus::Changed,
                Some((Some(3), Some(4))),
                None
            ),
            ("new.md", ChangeStatus::Added, None, None),
            ("scripts/check.py", ChangeStatus::Changed, None, Some(true)),
        ]
    );
    let patch = |path: &str| {
        changes
            .iter()
            .find(|c| c.path == path)
            .and_then(|c| c.patch.clone())
            .unwrap_or_default()
    };
    assert!(patch("SKILL.md").starts_with("--- a/SKILL.md\n+++ b/SKILL.md\n"));
    assert!(patch("SKILL.md").contains("-two\n+three\n"));
    assert!(patch("gone.md").starts_with("--- a/gone.md\n+++ /dev/null\n"));
    assert!(patch("new.md").starts_with("--- /dev/null\n+++ b/new.md\n"));
    assert_eq!(patch("scripts/check.py"), "", "only its mode changed");
    assert_eq!(super::diff(&new, &new), [], "nothing changes");
}

fn named(name: &str) -> Skill {
    validate(
        vec![
            skill_md(&format!("name: {name}\ndescription: The {name} skill.\n")),
            SkillFile {
                path: "run.sh".into(),
                content: b"#!/bin/sh\n".to_vec(),
                executable: true,
            },
        ],
        None,
    )
    .unwrap()
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn skills_are_their_owner_s_and_named_once(db: PgPool) {
    let id = save(&db, "ada", None, &named("writing"), None)
        .await
        .unwrap();
    assert!(matches!(
        save(&db, "ada", None, &named("writing"), None).await,
        Err(SkillError::Conflict(_))
    ));
    save(&db, "bob", None, &named("writing"), None)
        .await
        .expect("another owner's names are their own");
    let other = save(&db, "ada", None, &named("review"), None)
        .await
        .unwrap();
    assert!(matches!(
        save(&db, "ada", Some(other), &named("writing"), None).await,
        Err(SkillError::Conflict(_))
    ));
    assert!(matches!(
        save(&db, "bob", Some(id), &named("writing"), None).await,
        Err(SkillError::NotFound)
    ));

    let git = GitSource {
        repo: "o/skills".into(),
        path: "writing".into(),
        commit: COMMIT.into(),
    };
    save(&db, "ada", Some(id), &named("writing"), Some(&git))
        .await
        .unwrap();
    let ada = stored(&db, "ada", None).await.unwrap();
    let names: Vec<&str> = ada.iter().map(|s| s.skill.name.as_str()).collect();
    assert_eq!(names, ["review", "writing"]);
    assert_eq!(ada[1].git.as_ref(), Some(&git));
    assert_eq!(ada[1].skill, named("writing"), "files and all");
    assert_eq!(ada[0].git, None);

    assert!(!delete(&db, "bob", id).await.unwrap());
    assert!(delete(&db, "ada", id).await.unwrap());
    assert_eq!(stored(&db, "ada", None).await.unwrap().len(), 1);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn an_owner_s_skills_are_kept_small_together(db: PgPool) {
    let big = |name: &str| {
        let mut skill = named(name);
        skill.files.push(SkillFile {
            path: "big.bin".into(),
            content: vec![0; 3 << 20],
            executable: false,
        });
        skill
    };
    let first = save(&db, "ada", None, &big("one"), None).await.unwrap();
    save(&db, "ada", None, &big("two"), None).await.unwrap();
    assert!(matches!(
        save(&db, "ada", None, &big("three"), None).await,
        Err(SkillError::Invalid(m)) if m.contains("MiB")
    ));
    save(&db, "ada", Some(first), &big("one"), None)
        .await
        .expect("replacing one counts it once");
}

/// Each skill's name, and its files as (path, text, executable).
type Decoded = Vec<(String, Vec<(String, String, bool)>)>;

fn decoded(skills: &sloppod_protocol::link::Skills) -> Decoded {
    skills
        .skills
        .iter()
        .map(|s| {
            let files = s
                .files
                .iter()
                .map(|f| {
                    let content = base64::engine::general_purpose::STANDARD
                        .decode(&f.content_b64)
                        .unwrap();
                    (
                        f.path.clone(),
                        String::from_utf8(content).unwrap(),
                        f.executable,
                    )
                })
                .collect();
            (s.name.clone(), files)
        })
        .collect()
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn each_agent_gets_its_owner_s_skills_where_it_loads_them(db: PgPool) {
    save(&db, "ada", None, &named("writing"), None)
        .await
        .unwrap();
    save(&db, "bob", None, &named("other"), None).await.unwrap();
    let session = Uuid::now_v7();
    for (agent, dir) in [
        (
            &ClaudeCode as &dyn AgentAdapter,
            "/workspace/.claude/skills",
        ),
        (&Codex, "/workspace/home/.agents/skills"),
    ] {
        let skills = for_launch(&db, agent, "ada", SessionKind::Work, session)
            .await
            .unwrap();
        assert_eq!(skills.dir, dir);
        let SkillFile { content, .. } = named("writing").files.remove(0);
        assert_eq!(
            decoded(&skills),
            [(
                "writing".to_owned(),
                vec![
                    (
                        "SKILL.md".to_owned(),
                        String::from_utf8(content).unwrap(),
                        false
                    ),
                    ("run.sh".to_owned(), "#!/bin/sh\n".to_owned(), true),
                ]
            )]
        );
        let review = for_launch(&db, agent, "ada", SessionKind::Review, session)
            .await
            .unwrap();
        assert_eq!(
            (review.dir.as_str(), review.skills.len()),
            (dir, 0),
            "a review session gets none, and what was written before goes"
        );
    }
}

/// An agent that doesn't load skills, and one that can't take some.
struct Picky(bool);

impl AgentAdapter for Picky {
    fn manifest(&self) -> sloppod_contracts::Manifest {
        sloppod_contracts::Manifest::builtin("agent-picky")
    }
    fn agent(&self) -> String {
        "picky".into()
    }
    fn credential(&self) -> sloppod_contracts::NeededCredential {
        ClaudeCode.credential()
    }
    fn inference_capability(&self) -> String {
        ClaudeCode.inference_capability()
    }
    fn launch(&self, context: &sloppod_contracts::AgentContext) -> sloppod_contracts::AgentLaunch {
        ClaudeCode.launch(context)
    }
    fn skills_dir(&self, workdir: &str) -> Option<String> {
        self.0.then(|| format!("{workdir}/skills"))
    }
    fn refuses_skill(&self, skill: &Skill) -> Option<String> {
        (skill.name == "writing").then(|| "it can't run shell scripts".to_owned())
    }
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_skill_an_agent_can_t_take_is_said_so_and_left_out(db: PgPool) {
    save(&db, "ada", None, &named("writing"), None)
        .await
        .unwrap();
    save(&db, "ada", None, &named("review"), None)
        .await
        .unwrap();
    let session = Uuid::now_v7();
    assert!(
        for_launch(&db, &Picky(false), "ada", SessionKind::Work, session)
            .await
            .is_none()
    );
    let skills = for_launch(&db, &Picky(true), "ada", SessionKind::Work, session)
        .await
        .unwrap();
    let names: Vec<&str> = skills.skills.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["review"]);

    let mut agents = crate::adapter::Agents::default();
    agents.register(Arc::new(ClaudeCode));
    agents.register(Arc::new(Picky(true)));
    let stored = stored(&db, "ada", None).await.unwrap();
    let writing = stored.iter().find(|s| s.skill.name == "writing").unwrap();
    assert_eq!(
        writing.info(&agents).refused,
        [Refusal {
            agent: "picky".into(),
            reason: "it can't run shell scripts".into(),
        }]
    );
    let mut without = crate::adapter::Agents::default();
    without.register(Arc::new(Picky(false)));
    assert_eq!(
        writing.info(&without).refused[0].reason,
        "picky doesn't load skills."
    );
}

#[test]
fn a_file_where_another_needs_a_directory_is_refused() {
    let message = refused(
        vec![
            skill_md("name: x\ndescription: d\n"),
            file("scripts", "a file"),
            file("scripts/check.py", "print()"),
        ],
        None,
    );
    assert!(message.contains("`scripts` is a file"), "{message}");
    assert!(
        refused(
            vec![
                file("SKILL.md/inside", ""),
                skill_md("name: x\ndescription: d\n")
            ],
            None
        )
        .contains("`SKILL.md` is a file")
    );
}

#[tokio::test]
async fn a_skill_at_its_largest_fits_in_a_request_that_stores_it() {
    async fn took(Json(body): Json<SkillBody>) -> String {
        body.files.unwrap_or_default().len().to_string()
    }
    let router = Router::new()
        .route("/", axum::routing::post(took))
        .layer(body_limit());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await });
    let post = |content: String| {
        let url = url.clone();
        async move {
            reqwest::Client::new()
                .post(url)
                .json(&serde_json::json!({"files": [{"path": "big.md", "content": content}]}))
                .send()
                .await
                .unwrap()
                .status()
        }
    };
    // Text of control characters is six times its size as JSON: far over axum's default of 2 MiB.
    assert_eq!(post("\u{1}".repeat(MAX_SKILL_BYTES)).await, StatusCode::OK);
    assert_eq!(
        post("x".repeat(MAX_BODY_BYTES)).await,
        StatusCode::PAYLOAD_TOO_LARGE
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_skill_on_a_forgejo_is_fetched_with_a_token_for_its_host(db: PgPool) {
    let key = base64::engine::general_purpose::STANDARD.encode([7u8; 32]);
    let credentials = Credentials::new(
        db.clone(),
        sloppod_base::vault::Vault::from_base64(&key).unwrap(),
    )
    .await
    .unwrap();
    const REPO: &str = "git.example.com/o/skills";
    let refusal = |r: SkillResult<Source>| match r {
        Err(SkillError::Invalid(message)) => message,
        Err(e) => panic!("expected a refusal, got {e:?}"),
        Ok(_) => panic!("expected a refusal"),
    };
    assert!(refusal(source(&credentials, "dev", REPO).await).contains("needs a Forgejo token"));
    let token = |host: &str| Forgejo::new(host, "token".into(), "bot".into()).unwrap();
    credentials
        .add_forgejo_client("dev", serde_json::json!({}), token("other.example.org"))
        .await;
    credentials
        .add_forgejo_client(
            "someone-else",
            serde_json::json!({}),
            token("git.example.com"),
        )
        .await;
    assert!(
        refusal(source(&credentials, "dev", REPO).await).contains("needs a Forgejo token"),
        "neither another host's token nor another owner's"
    );
    credentials
        .add_forgejo_client("dev", serde_json::json!({}), token("git.example.com"))
        .await;
    match source(&credentials, "dev", REPO).await {
        Ok(Source::Forgejo(forgejo)) => assert_eq!(forgejo.host(), "git.example.com"),
        _ => panic!("expected the token for git.example.com"),
    }
    assert!(refusal(source(&credentials, "dev", "o/r/x").await).contains("isn't a repository"));
}
