//! One `Config` per train. From a TOML file naming any number of repositories, or from the
//! `TRAIN_*` variables for a single one.
use crate::http::Http;
use crate::state::Store;
use crate::util::{other, Result};
use serde::Deserialize;
use std::collections::HashSet;
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ForgeKind {
    GitLab,
    Forgejo,
}

#[derive(Clone, Debug)]
pub struct Config {
    pub url: String,
    pub project_id: Option<i64>,
    pub project_path: String,
    pub target_branch: String,
    pub train_user: String,
    pub depth: usize,
    pub required_approvals: usize,
    pub ci_timeout: i64,
    pub pipeline_appear: i64,
    pub sync_timeout: i64,
    pub workdir: String,
    pub git_url: String,
    pub committer_email: String,
    pub forge: ForgeKind,
    pub autodetect_asserted: bool,
    /// Build a car while the request's own pipeline is still running.
    pub early_cars: bool,
}

#[derive(Clone, Debug)]
pub enum StoreAt {
    File(PathBuf),
    ConfigMap { api: String, namespace: String, name: String, token_file: Option<PathBuf>, ca_file: Option<PathBuf> },
}

impl StoreAt {
    pub fn open(&self) -> Result<Store> {
        Ok(match self {
            StoreAt::File(path) => Store::File { path: path.clone() },
            StoreAt::ConfigMap { api, namespace, name, token_file, ca_file } => Store::ConfigMap {
                http: Http { follow: true, ca: ca_file.clone().filter(|_| api.starts_with("https:")) },
                api: api.trim_end_matches('/').to_owned(),
                namespace: namespace.clone(),
                name: name.clone(),
                token_file: token_file.clone(),
            },
        })
    }

    fn key(&self) -> String {
        match self {
            StoreAt::File(path) => format!("file:{}", path.display()),
            StoreAt::ConfigMap { api, namespace, name, .. } => format!("{api}/{namespace}/{name}"),
        }
    }
}

/// Everything needed to run one train.
#[derive(Clone, Debug)]
pub struct Train {
    pub name: String,
    pub cfg: Config,
    pub token_file: PathBuf,
    pub webhook_secret_file: Option<PathBuf>,
    pub store: StoreAt,
}

#[derive(Debug)]
pub struct Service {
    pub trains: Vec<Train>,
    pub listen: Option<String>,
    pub poll_seconds: u64,
    pub heartbeat_seconds: u64,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Repo {
    name: String,
    forge: Option<ForgeKind>,
    url: String,
    repo: String,
    user: String,
    token_file: PathBuf,
    webhook_secret_file: Option<PathBuf>,
    project_id: Option<i64>,
    target_branch: Option<String>,
    depth: Option<usize>,
    required_approvals: Option<i64>,
    ci_timeout_seconds: Option<i64>,
    pipeline_appear_seconds: Option<i64>,
    sync_timeout_seconds: Option<i64>,
    workdir: Option<String>,
    git_url: Option<String>,
    committer_email: Option<String>,
    autodetect_manual_merge: Option<bool>,
    early_cars: Option<bool>,
    state_file: Option<PathBuf>,
    state_configmap: Option<String>,
    state_namespace: Option<String>,
    kube_api: Option<String>,
    kube_token_file: Option<String>,
    kube_ca_file: Option<String>,
}

const SERVICE_ACCOUNT: &str = "/var/run/secrets/kubernetes.io/serviceaccount";

fn train(r: Repo, work_dir: &str) -> Result<Train> {
    let bad = |m: &str| other(format!("{}: {m}", r.name));
    if r.name.is_empty() || !r.name.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)) {
        return Err(bad("name must be letters, digits, '-', '_' or '.'"));
    }
    let depth = r.depth.unwrap_or(3);
    if !(1..=10).contains(&depth) {
        return Err(bad("depth must be between 1 and 10"));
    }
    let required_approvals =
        usize::try_from(r.required_approvals.unwrap_or(0)).map_err(|_| bad("required_approvals cannot be negative"))?;
    let url = r.url.trim_end_matches('/').to_owned();
    let project_path = r.repo.trim_matches('/').to_owned();
    if url.is_empty() || project_path.is_empty() || r.user.is_empty() || r.token_file.as_os_str().is_empty() {
        return Err(bad("url, repo, user and token_file are required"));
    }
    let or_default =
        |value: &Option<String>, default: String| value.clone().filter(|v| !v.is_empty()).unwrap_or(default);
    // An empty path means "send none": a fake API server in tests.
    let path = |value: &Option<String>, file: &str| {
        Some(value.clone().unwrap_or_else(|| format!("{SERVICE_ACCOUNT}/{file}")))
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let store = match (&r.state_file, &r.state_namespace) {
        (Some(file), _) => StoreAt::File(file.clone()),
        (None, Some(namespace)) => StoreAt::ConfigMap {
            api: or_default(&r.kube_api, "https://kubernetes.default.svc".into()),
            namespace: namespace.clone(),
            name: or_default(&r.state_configmap, "ququ-state".into()),
            token_file: path(&r.kube_token_file, "token"),
            ca_file: path(&r.kube_ca_file, "ca.crt"),
        },
        (None, None) => return Err(bad("set state_file, or state_namespace for a ConfigMap")),
    };
    let cfg = Config {
        git_url: or_default(&r.git_url, format!("{url}/{project_path}.git")),
        committer_email: or_default(&r.committer_email, format!("{}@noreply.invalid", r.user)),
        workdir: or_default(&r.workdir, format!("{work_dir}/{}/repo", r.name)),
        target_branch: or_default(&r.target_branch, "main".into()),
        url,
        project_id: r.project_id,
        project_path,
        train_user: r.user.clone(),
        depth,
        required_approvals,
        ci_timeout: r.ci_timeout_seconds.unwrap_or(3600),
        pipeline_appear: r.pipeline_appear_seconds.unwrap_or(600),
        sync_timeout: r.sync_timeout_seconds.unwrap_or(600),
        forge: r.forge.unwrap_or(ForgeKind::Forgejo),
        autodetect_asserted: r.autodetect_manual_merge.unwrap_or(false),
        early_cars: r.early_cars.unwrap_or(false),
    };
    Ok(Train { name: r.name, cfg, token_file: r.token_file, webhook_secret_file: r.webhook_secret_file, store })
}

/// Two trains sharing a branch, a state object or a clone would fight each other.
fn distinct(trains: &[Train]) -> Result<()> {
    let mut seen = HashSet::new();
    for t in trains {
        let c = &t.cfg;
        for key in [
            format!("name {}", t.name),
            format!("branch {}/{}:{}", c.url, c.project_path, c.target_branch),
            format!("state {}", t.store.key()),
            format!("workdir {}", c.workdir),
        ] {
            if let Some(key) = seen.replace(key) {
                return Err(other(format!("two repositories share {key}")));
            }
        }
    }
    Ok(())
}

/// Parses the multi-repository file. `[defaults]` applies to every `[[repo]]` that does not say
/// otherwise; `state_dir` gives each repo its own state file.
pub fn from_toml(text: &str) -> Result<Service> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct File {
        listen: Option<String>,
        poll_seconds: Option<u64>,
        heartbeat_seconds: Option<u64>,
        work_dir: Option<String>,
        state_dir: Option<PathBuf>,
        #[serde(default)]
        defaults: toml::Table,
        repo: Vec<toml::Table>,
    }
    let file: File = toml::from_str(text)?;
    let work_dir = file.work_dir.unwrap_or_else(|| "/work".into());
    let mut trains = vec![];
    for table in file.repo {
        let mut merged = file.defaults.clone();
        merged.extend(table);
        let mut repo: Repo = merged.try_into()?;
        if repo.state_file.is_none() && repo.state_namespace.is_none() {
            repo.state_file = file.state_dir.as_ref().map(|d| d.join(format!("{}.json", repo.name)));
        }
        trains.push(train(repo, &work_dir)?);
    }
    if trains.is_empty() {
        return Err(other("no [[repo]] configured"));
    }
    distinct(&trains)?;
    Ok(Service {
        trains,
        listen: file.listen,
        poll_seconds: file.poll_seconds.unwrap_or(15),
        heartbeat_seconds: file.heartbeat_seconds.unwrap_or(600),
    })
}

/// The single-repository form: the same variables the Python controller read.
pub fn from_env(env: &dyn Fn(&str) -> Option<String>) -> Result<Service> {
    let need = |k: &str| env(k).ok_or_else(|| other(format!("{k} is required")));
    let number = |k: &str| -> Result<Option<i64>> {
        env(k)
            .filter(|v| !v.is_empty())
            .map(|v| v.parse().map_err(|_| other(format!("{k} must be a number"))))
            .transpose()
    };
    let forge = match env("TRAIN_FORGE").as_deref() {
        None | Some("gitlab") => ForgeKind::GitLab,
        Some("forgejo") => ForgeKind::Forgejo,
        Some(_) => return Err(other("TRAIN_FORGE must be gitlab or forgejo")),
    };
    let gitlab = forge == ForgeKind::GitLab;
    let mut repo = Repo {
        name: "train".into(),
        forge: Some(forge),
        url: need(if gitlab { "GITLAB_URL" } else { "FORGEJO_URL" })?,
        repo: need(if gitlab { "TRAIN_PROJECT_PATH" } else { "TRAIN_REPO" })?,
        user: need("TRAIN_USER")?,
        token_file: need(if gitlab { "GITLAB_TOKEN_FILE" } else { "FORGEJO_TOKEN_FILE" })?.into(),
        webhook_secret_file: env("TRAIN_WEBHOOK_SECRET_FILE").map(PathBuf::from),
        project_id: number("TRAIN_PROJECT_ID")?,
        target_branch: env("TRAIN_TARGET_BRANCH"),
        depth: number("TRAIN_DEPTH")?.map(|d| d as usize),
        required_approvals: number("TRAIN_REQUIRED_APPROVALS")?,
        ci_timeout_seconds: number("TRAIN_CI_TIMEOUT_SECONDS")?,
        pipeline_appear_seconds: number("TRAIN_PIPELINE_APPEAR_SECONDS")?,
        sync_timeout_seconds: number("TRAIN_SYNC_TIMEOUT_SECONDS")?,
        workdir: Some(env("TRAIN_WORKDIR").unwrap_or_else(|| "/work/repo".into())),
        git_url: env("TRAIN_GIT_URL"),
        committer_email: env("TRAIN_COMMITTER_EMAIL"),
        autodetect_manual_merge: Some(
            env("TRAIN_FORGEJO_AUTODETECT_MANUAL_MERGE").is_some_and(|v| v.eq_ignore_ascii_case("true")),
        ),
        early_cars: Some(env("TRAIN_EARLY_CARS").is_some_and(|v| v.eq_ignore_ascii_case("true"))),
        ..Repo::default()
    };
    match env("TRAIN_STATE_BACKEND").as_deref().unwrap_or("k8s") {
        "file" => repo.state_file = Some(need("TRAIN_STATE_FILE")?.into()),
        "k8s" => {
            repo.state_namespace = Some(need("TRAIN_STATE_NAMESPACE")?);
            repo.state_configmap = env("TRAIN_STATE_CONFIGMAP");
            repo.kube_api = env("TRAIN_KUBE_API");
            repo.kube_token_file = env("TRAIN_KUBE_TOKEN_FILE");
        }
        unknown => return Err(other(format!("unknown TRAIN_STATE_BACKEND {unknown}"))),
    }
    let seconds = |k: &str, default| Ok::<_, crate::util::Error>(number(k)?.map_or(default, |v| v.max(1) as u64));
    Ok(Service {
        trains: vec![train(repo, "/work")?],
        listen: env("TRAIN_LISTEN"),
        poll_seconds: seconds("TRAIN_POLL_SECONDS", 15)?,
        heartbeat_seconds: seconds("TRAIN_HEARTBEAT_SECONDS", 600)?,
    })
}

#[cfg(test)]
impl Config {
    pub fn test(repo: &str) -> Config {
        let text = format!(
            "state_dir = '/tmp/s'\nwork_dir = '/tmp/w'\n[[repo]]\nname = 't'\nurl = 'http://forge.test/'\n\
             repo = '{repo}'\nuser = 'train-bot'\ntoken_file = '/tmp/t'\n"
        );
        from_toml(&text).unwrap().trains.remove(0).cfg
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "state_dir = '/s'\n[defaults]\nurl = 'http://f'\nuser = 'bot'\ntoken_file = '/t'\n";

    #[test]
    fn five_repositories_get_their_own_state_and_clone() {
        let repos: String = (1..=5).map(|i| format!("[[repo]]\nname = 'r{i}'\nrepo = 'me/r{i}'\n")).collect();
        let service = from_toml(&format!("{BASE}{repos}")).unwrap();
        assert_eq!(service.trains.len(), 5);
        assert_eq!(service.trains[4].cfg.workdir, "/work/r5/repo");
        assert_eq!(service.trains[4].cfg.git_url, "http://f/me/r5.git");
        assert!(matches!(&service.trains[4].store, StoreAt::File(p) if p.ends_with("r5.json")));
    }

    #[test]
    fn refuses_trains_that_would_fight_and_bad_values() {
        let one = "[[repo]]\nname = 'a'\nrepo = 'me/a'\n";
        for second in [
            "[[repo]]\nname = 'a'\nrepo = 'me/b'\n",
            "[[repo]]\nname = 'b'\nrepo = 'me/a'\n",
            "[[repo]]\nname = 'b'\nrepo = 'me/b'\nstate_file = '/s/a.json'\n",
            "[[repo]]\nname = 'b'\nrepo = 'me/b'\ndepth = 11\n",
            "[[repo]]\nname = 'b'\nrepo = 'me/b'\nrequired_approvals = -1\n",
            "[[repo]]\nname = 'b'\nrepo = 'me/b'\ntypo = 1\n",
        ] {
            assert!(from_toml(&format!("{BASE}{one}{second}")).is_err(), "{second}");
        }
    }

    #[test]
    fn reads_the_environment_the_python_controller_read() {
        let env = |k: &str| {
            Some(
                match k {
                    "TRAIN_FORGE" => "forgejo",
                    "FORGEJO_URL" => "http://forgejo:3000/",
                    "TRAIN_REPO" => "me/r",
                    "TRAIN_USER" => "bot",
                    "FORGEJO_TOKEN_FILE" => "/t",
                    "TRAIN_STATE_NAMESPACE" => "ququ",
                    "TRAIN_FORGEJO_AUTODETECT_MANUAL_MERGE" => "true",
                    _ => return None,
                }
                .to_owned(),
            )
        };
        let train = from_env(&env).unwrap().trains.remove(0);
        assert!(train.cfg.autodetect_asserted && train.cfg.forge == ForgeKind::Forgejo);
        assert!(!train.cfg.early_cars, "early cars are off by default");
        assert_eq!(train.cfg.git_url, "http://forgejo:3000/me/r.git");
        assert!(matches!(train.store, StoreAt::ConfigMap { ref name, .. } if name == "ququ-state"));
    }
}
