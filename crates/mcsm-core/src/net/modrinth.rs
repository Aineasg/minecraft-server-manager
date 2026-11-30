//! Modrinth API v2 (`api.modrinth.com/v2`): mod search, version listings,
//! hash-keyed bulk update checks, and dependency resolution.

use std::collections::{HashMap, HashSet, VecDeque};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::net::client::{self, Http};

const BASE: &str = "https://api.modrinth.com/v2";
const SERVICE: &str = "Modrinth";

/// One row in a search response.
#[derive(Debug, Clone, Deserialize)]
pub struct SearchHit {
    pub project_id: String,
    pub slug: String,
    pub title: String,
    pub description: String,
    pub downloads: u64,
    #[serde(default)]
    pub icon_url: Option<String>,
    #[serde(default)]
    pub categories: Vec<String>,
    /// Latest Minecraft version the project supports, as reported by search.
    #[serde(default)]
    pub latest_version: Option<String>,
    /// Every Minecraft version the project has a build for, oldest first —
    /// across all loaders, so presence is not proof of a Fabric build, but
    /// absence is proof there is none.
    #[serde(default)]
    pub versions: Vec<String>,
}

impl SearchHit {
    /// Why this project cannot be installed on `mc`, or `None` if Modrinth
    /// lists a build for it.
    #[must_use]
    pub fn unavailable_reason(&self, mc: &str) -> Option<String> {
        if self.versions.iter().any(|v| v == mc) {
            return None;
        }
        let newest: Vec<&str> = self
            .versions
            .iter()
            .rev()
            .take(3)
            .rev()
            .map(String::as_str)
            .collect();
        Some(if newest.is_empty() {
            format!("No build for Minecraft {mc}")
        } else {
            format!(
                "No build for Minecraft {mc} — available for {}",
                newest.join(", ")
            )
        })
    }
}

/// The hits from a version-agnostic search that the version-scoped search
/// left out because they have no build for `mc`, at most `max` of them.
///
/// Shown under the real results so a mod the user searched for by name does
/// not just silently vanish — it appears, with the versions it does support.
#[must_use]
pub fn unavailable_hits(
    available: &[SearchHit],
    any_version: Vec<SearchHit>,
    mc: &str,
    max: usize,
) -> Vec<SearchHit> {
    any_version
        .into_iter()
        .filter(|h| !available.iter().any(|a| a.project_id == h.project_id))
        .filter(|h| h.unavailable_reason(mc).is_some())
        .take(max)
        .collect()
}

#[derive(Debug, Clone, Deserialize)]
pub struct SearchResults {
    pub hits: Vec<SearchHit>,
    pub total_hits: u64,
    pub offset: u64,
    pub limit: u64,
}

/// Inputs for a mod search, scoped to the installed server.
#[derive(Debug, Clone)]
pub struct SearchParams {
    pub query: String,
    pub limit: u32,
    pub offset: u32,
    pub minecraft_version: String,
    /// Loader name, always `"fabric"` here but kept explicit.
    pub loader: String,
    /// Exclude mods that only run on the client.
    pub server_side_only: bool,
    /// Drop the `versions:` facet, to find projects that exist but have no
    /// build for [`minecraft_version`](Self::minecraft_version).
    pub any_version: bool,
}

impl SearchParams {
    #[must_use]
    pub fn new(query: impl Into<String>, minecraft_version: impl Into<String>) -> Self {
        Self {
            query: query.into(),
            limit: 20,
            offset: 0,
            minecraft_version: minecraft_version.into(),
            loader: "fabric".to_string(),
            server_side_only: true,
            any_version: false,
        }
    }

    /// Build the `facets` query parameter Modrinth expects: an array of AND
    /// groups, each group an array of OR alternatives.
    #[must_use]
    pub fn facets_json(&self) -> String {
        let mut groups: Vec<Vec<String>> = vec![
            vec![format!("project_type:{}", "mod")],
            vec![format!("categories:{}", self.loader)],
        ];
        if !self.any_version {
            groups.push(vec![format!("versions:{}", self.minecraft_version)]);
        }
        if self.server_side_only {
            groups.push(vec![
                "server_side:required".to_string(),
                "server_side:optional".to_string(),
            ]);
        }
        serde_json::to_string(&groups).expect("facet strings always serialise")
    }
}

/// A published version of a project.
#[derive(Debug, Clone, Deserialize)]
pub struct Version {
    pub id: String,
    #[serde(default)]
    pub project_id: String,
    pub name: String,
    pub version_number: String,
    #[serde(default)]
    pub game_versions: Vec<String>,
    #[serde(default)]
    pub loaders: Vec<String>,
    /// RFC 3339; sorts lexicographically for `Z`-offset timestamps.
    #[serde(default)]
    pub date_published: String,
    #[serde(default)]
    pub dependencies: Vec<Dependency>,
    pub files: Vec<VersionFile>,
    /// `release`, `beta` or `alpha`.
    #[serde(default)]
    pub version_type: String,
    /// Where the version runs, e.g. `client_only`, `server_only`,
    /// `client_and_server`; absent on older API responses.
    #[serde(default)]
    pub environment: Option<String>,
}

impl Version {
    /// Modrinth says this build only runs on the client; loading it on a
    /// dedicated server crashes at startup.
    #[must_use]
    pub fn client_only(&self) -> bool {
        self.environment.as_deref() == Some("client_only")
    }
}

impl Version {
    /// The file to download: the one marked `primary`, else the first.
    #[must_use]
    pub fn primary_file(&self) -> Option<&VersionFile> {
        self.files
            .iter()
            .find(|f| f.primary)
            .or_else(|| self.files.first())
    }

    #[must_use]
    pub fn supports(&self, mc: &str, loader: &str) -> bool {
        self.game_versions.iter().any(|v| v == mc) && self.loaders.iter().any(|l| l == loader)
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct VersionFile {
    pub hashes: FileHashes,
    pub url: String,
    pub filename: String,
    #[serde(default)]
    pub primary: bool,
    #[serde(default)]
    pub size: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct FileHashes {
    pub sha1: String,
    pub sha512: String,
}

/// How one project depends on another.
#[derive(Debug, Clone, Deserialize)]
pub struct Dependency {
    #[serde(default)]
    pub version_id: Option<String>,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub file_name: Option<String>,
    pub dependency_type: DependencyType,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DependencyType {
    Required,
    Optional,
    Incompatible,
    /// Bundled inside the parent jar; nothing to install.
    Embedded,
}

/// Result of walking a version's dependency graph.
#[derive(Debug, Default, Clone)]
pub struct Resolution {
    /// The requested version plus every `required` dependency, de-duplicated by
    /// project. The first element is the originally requested version.
    pub to_install: Vec<Version>,
    /// `optional` dependencies, offered to the user but not added automatically.
    pub optional: Vec<String>,
    /// Projects the graph marks `incompatible`; the caller must check these
    /// against what is already installed.
    pub incompatible: Vec<String>,
}

/// Abstraction over "fetch versions for a project" so the resolver can be unit
/// tested without a network.
pub trait VersionResolver {
    fn project_versions(
        &self,
        project_id: &str,
        mc: &str,
        loader: &str,
    ) -> impl std::future::Future<Output = Result<Vec<Version>>>;

    fn get_version(&self, version_id: &str) -> impl std::future::Future<Output = Result<Version>>;
}

/// Pick the newest version compatible with `mc` + `loader`.
#[must_use]
pub fn choose_version<'a>(versions: &'a [Version], mc: &str, loader: &str) -> Option<&'a Version> {
    versions
        .iter()
        .filter(|v| v.supports(mc, loader))
        .max_by(|a, b| a.date_published.cmp(&b.date_published))
}

/// Walk `root`'s dependency graph, collecting everything that must be installed.
///
/// * `required` dependencies are resolved recursively (breadth-first, with a
///   visited-set so cycles and diamonds terminate).
/// * `optional` and `incompatible` are recorded, not followed.
/// * `embedded` is ignored.
pub async fn resolve<R: VersionResolver>(
    resolver: &R,
    root: Version,
    mc: &str,
    loader: &str,
) -> Result<Resolution> {
    let mut out = Resolution::default();
    let mut seen: HashSet<String> = HashSet::new();
    let mut queued: HashSet<String> = HashSet::new();
    let mut queue: VecDeque<Version> = VecDeque::new();

    if !root.project_id.is_empty() {
        queued.insert(root.project_id.clone());
    }
    queue.push_back(root);

    while let Some(version) = queue.pop_front() {
        if !version.project_id.is_empty() && !seen.insert(version.project_id.clone()) {
            continue;
        }

        for dep in &version.dependencies {
            match dep.dependency_type {
                DependencyType::Optional => {
                    if let Some(pid) = &dep.project_id {
                        out.optional.push(pid.clone());
                    }
                }
                DependencyType::Incompatible => {
                    if let Some(pid) = &dep.project_id {
                        out.incompatible.push(pid.clone());
                    }
                }
                DependencyType::Embedded => {}
                DependencyType::Required => {
                    let resolved = resolve_required(resolver, dep, mc, loader).await?;
                    let pid = resolved.project_id.clone();
                    if pid.is_empty() || (!seen.contains(&pid) && queued.insert(pid)) {
                        queue.push_back(resolved);
                    }
                }
            }
        }
        out.to_install.push(version);
    }

    out.optional.retain(|pid| !seen.contains(pid));
    out.optional.sort();
    out.optional.dedup();
    out.incompatible.sort();
    out.incompatible.dedup();
    Ok(out)
}

async fn resolve_required<R: VersionResolver>(
    resolver: &R,
    dep: &Dependency,
    mc: &str,
    loader: &str,
) -> Result<Version> {
    // A dependency pinned to one exact version is only honoured when that
    // version runs on this server. Authors pin a build for whatever Minecraft
    // version they released against, so following the pin blindly installs,
    // say, a 26.3 library onto a 26.1 server, which Fabric then refuses to
    // start. Fall back to the project's newest build that does fit.
    let pinned_project = match &dep.version_id {
        Some(vid) => {
            let pinned = resolver.get_version(vid).await?;
            if pinned.supports(mc, loader) {
                return Ok(pinned);
            }
            Some(pinned.project_id)
        }
        None => None,
    };
    let pid = dep
        .project_id
        .as_deref()
        .or(pinned_project.as_deref().filter(|p| !p.is_empty()))
        .ok_or_else(|| {
            Error::Dependency("a required dependency names neither a project nor a version".into())
        })?;
    let candidates = resolver.project_versions(pid, mc, loader).await?;
    choose_version(&candidates, mc, loader)
        .cloned()
        .ok_or_else(|| {
            Error::Dependency(format!(
                "required dependency `{pid}` has no build for Minecraft {mc} / {loader}"
            ))
        })
}

/// Client over the Modrinth REST API.
#[derive(Debug, Clone)]
pub struct Modrinth {
    http: Http,
}

impl Modrinth {
    #[must_use]
    pub fn new(http: Http) -> Self {
        Self { http }
    }

    pub async fn search(&self, params: &SearchParams) -> Result<SearchResults> {
        let url = format!(
            "{BASE}/search?query={}&limit={}&offset={}&index=relevance&facets={}",
            client::urlencode(&params.query),
            params.limit,
            params.offset,
            client::urlencode(&params.facets_json()),
        );
        self.http.get_json(SERVICE, &url).await
    }

    pub async fn get_version(&self, version_id: &str) -> Result<Version> {
        // IDs come from API responses; encoding keeps them from changing the
        // shape of the path even if a peer ever returns something odd.
        self.http
            .get_json(
                SERVICE,
                &format!("{BASE}/version/{}", client::urlencode(version_id)),
            )
            .await
    }

    pub async fn project_versions(
        &self,
        project: &str,
        mc: &str,
        loader: &str,
    ) -> Result<Vec<Version>> {
        let url = format!(
            "{BASE}/project/{}/version?loaders=[\"{loader}\"]&game_versions=[\"{mc}\"]",
            client::urlencode(project)
        );
        self.http.get_json(SERVICE, &urlencode_query(&url)).await
    }

    /// Identify local jars by SHA-512: returns `hash -> Version` for the ones
    /// Modrinth recognises (`POST /v2/version_files`). Used to learn the
    /// installed build's publish date and project, so updates never go
    /// backwards and dependencies already present are not installed twice.
    pub async fn versions_by_hash(
        &self,
        sha512_hashes: &[String],
    ) -> Result<HashMap<String, Version>> {
        if sha512_hashes.is_empty() {
            return Ok(HashMap::new());
        }
        let body = HashLookup {
            hashes: sha512_hashes,
            algorithm: "sha512",
        };
        self.http
            .post_json(SERVICE, &format!("{BASE}/version_files"), &body)
            .await
    }

    /// For each hash, the latest version compatible with `mc` + `loader`
    /// (Modrinth's bulk update endpoint). Absent from the map means up to date
    /// or unknown.
    pub async fn check_updates(
        &self,
        sha512_hashes: &[String],
        mc: &str,
        loader: &str,
        version_types: &[&str],
    ) -> Result<HashMap<String, Version>> {
        if sha512_hashes.is_empty() {
            return Ok(HashMap::new());
        }
        let body = UpdateLookup {
            hashes: sha512_hashes,
            algorithm: "sha512",
            loaders: [loader],
            game_versions: [mc],
            version_types,
        };
        self.http
            .post_json(SERVICE, &format!("{BASE}/version_files/update"), &body)
            .await
    }
}

impl VersionResolver for Modrinth {
    async fn project_versions(
        &self,
        project_id: &str,
        mc: &str,
        loader: &str,
    ) -> Result<Vec<Version>> {
        Modrinth::project_versions(self, project_id, mc, loader).await
    }

    async fn get_version(&self, version_id: &str) -> Result<Version> {
        Modrinth::get_version(self, version_id).await
    }
}

#[derive(Serialize)]
struct HashLookup<'a> {
    hashes: &'a [String],
    algorithm: &'a str,
}

#[derive(Serialize)]
struct UpdateLookup<'a> {
    hashes: &'a [String],
    algorithm: &'a str,
    loaders: [&'a str; 1],
    game_versions: [&'a str; 1],
    version_types: &'a [&'a str],
}

/// Encode only the part of `url` after the first `?`, leaving the path intact.
fn urlencode_query(url: &str) -> String {
    match url.split_once('?') {
        None => url.to_string(),
        Some((path, query)) => {
            let encoded: Vec<String> = query
                .split('&')
                .map(|pair| match pair.split_once('=') {
                    Some((k, v)) => format!("{k}={}", client::urlencode(v)),
                    None => pair.to_string(),
                })
                .collect();
            format!("{path}?{}", encoded.join("&"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(id: &str, project: &str, mc: &[&str], deps: Vec<Dependency>) -> Version {
        Version {
            id: id.into(),
            project_id: project.into(),
            name: id.into(),
            version_number: id.into(),
            game_versions: mc.iter().map(|s| (*s).to_string()).collect(),
            loaders: vec!["fabric".into()],
            date_published: format!("2025-01-01T00:00:0{}Z", id.len() % 10),
            dependencies: deps,
            files: vec![VersionFile {
                hashes: FileHashes {
                    sha1: "".into(),
                    sha512: format!("{id}-sha"),
                },
                url: format!("https://cdn/{id}.jar"),
                filename: format!("{id}.jar"),
                primary: true,
                size: 1,
            }],
            version_type: "release".into(),
            environment: None,
        }
    }

    fn req(project: &str) -> Dependency {
        Dependency {
            version_id: None,
            project_id: Some(project.into()),
            file_name: None,
            dependency_type: DependencyType::Required,
        }
    }

    struct MapResolver {
        by_project: HashMap<String, Vec<Version>>,
    }

    impl VersionResolver for MapResolver {
        async fn project_versions(
            &self,
            project_id: &str,
            _mc: &str,
            _loader: &str,
        ) -> Result<Vec<Version>> {
            Ok(self.by_project.get(project_id).cloned().unwrap_or_default())
        }
        async fn get_version(&self, version_id: &str) -> Result<Version> {
            self.by_project
                .values()
                .flatten()
                .find(|v| v.id == version_id)
                .cloned()
                .ok_or_else(|| Error::Dependency(format!("no such version {version_id}")))
        }
    }

    #[test]
    fn facets_include_loader_version_and_server_side() {
        let p = SearchParams::new("sodium", "1.21.4");
        let f = p.facets_json();
        assert!(f.contains("project_type:mod"));
        assert!(f.contains("categories:fabric"));
        assert!(f.contains("versions:1.21.4"));
        assert!(f.contains("server_side:required"));

        let any = SearchParams {
            any_version: true,
            ..SearchParams::new("sodium", "1.21.4")
        };
        assert!(!any.facets_json().contains("versions:"));
        assert!(any.facets_json().contains("categories:fabric"));
    }

    fn hit(id: &str, versions: &[&str]) -> SearchHit {
        SearchHit {
            project_id: id.into(),
            slug: id.into(),
            title: id.into(),
            description: String::new(),
            downloads: 0,
            icon_url: None,
            categories: Vec::new(),
            latest_version: versions.last().map(|v| (*v).to_string()),
            versions: versions.iter().map(|v| (*v).to_string()).collect(),
        }
    }

    /// Biomes O' Plenty has 26.1.2, 26.2 and 26.3 builds but none for
    /// 26.1.1: on a 26.1.1 server it must show up, with that reason, rather
    /// than not at all.
    #[test]
    fn projects_without_a_build_for_this_version_are_listed_with_why() {
        let bop = hit("bop", &["1.21.11", "26.1.2", "26.2", "26.3"]);
        assert_eq!(
            bop.unavailable_reason("26.1.1").as_deref(),
            Some("No build for Minecraft 26.1.1 — available for 26.1.2, 26.2, 26.3")
        );
        assert_eq!(bop.unavailable_reason("26.2"), None);
        assert_eq!(
            hit("x", &[]).unavailable_reason("26.1.1").as_deref(),
            Some("No build for Minecraft 26.1.1")
        );

        let available = vec![hit("lithium", &["26.1.1"])];
        let any = vec![
            hit("lithium", &["26.1.1"]),       // already in the real results
            bop,                               // has no 26.1.1 build
            hit("other", &["26.1.1", "26.3"]), // would have matched; not "unavailable"
        ];
        let extra = unavailable_hits(&available, any, "26.1.1", 5);
        assert_eq!(
            extra
                .iter()
                .map(|h| h.project_id.as_str())
                .collect::<Vec<_>>(),
            ["bop"]
        );
    }

    /// A dependency pinned to a build for another Minecraft version must not
    /// be installed as-is — that is how a 26.3 library lands on a 26.1 server
    /// and Fabric refuses to start.
    #[tokio::test]
    async fn a_pinned_dependency_for_the_wrong_version_falls_back() {
        let mut by_project = HashMap::new();
        by_project.insert(
            "glitchcore".to_string(),
            vec![
                version("gc-263", "glitchcore", &["26.3"], vec![]),
                version("gc-2612", "glitchcore", &["26.1.2"], vec![]),
            ],
        );
        let resolver = MapResolver { by_project };
        let pinned = |vid: &str, project: Option<&str>| Dependency {
            version_id: Some(vid.into()),
            project_id: project.map(Into::into),
            file_name: None,
            dependency_type: DependencyType::Required,
        };

        for dep in [pinned("gc-263", Some("glitchcore")), pinned("gc-263", None)] {
            let root = version("r1", "root", &["26.1.2"], vec![dep]);
            let res = resolve(&resolver, root, "26.1.2", "fabric").await.unwrap();
            assert_eq!(res.to_install[1].id, "gc-2612");
        }

        // A pin that does fit is honoured exactly.
        let root = version("r1", "root", &["26.3"], vec![pinned("gc-263", None)]);
        let res = resolve(&resolver, root, "26.3", "fabric").await.unwrap();
        assert_eq!(res.to_install[1].id, "gc-263");

        // No build at all for this version: a clear error, nothing installed.
        let root = version("r1", "root", &["26.1.1"], vec![pinned("gc-263", None)]);
        let err = resolve(&resolver, root, "26.1.1", "fabric")
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("no build for Minecraft 26.1.1"),
            "{err}"
        );
    }

    #[test]
    fn choose_version_prefers_newest_compatible() {
        let vs = vec![
            Version {
                date_published: "2024-01-01T00:00:00Z".into(),
                ..version("old", "p", &["1.21.4"], vec![])
            },
            Version {
                date_published: "2025-06-01T00:00:00Z".into(),
                ..version("new", "p", &["1.21.4"], vec![])
            },
            Version {
                date_published: "2025-09-01T00:00:00Z".into(),
                ..version("wrongmc", "p", &["1.20.1"], vec![])
            },
        ];
        assert_eq!(choose_version(&vs, "1.21.4", "fabric").unwrap().id, "new");
    }

    #[tokio::test]
    async fn resolves_required_chain_and_dedups_diamond() {
        // root -> a, b ; a -> c ; b -> c   (c must appear exactly once)
        let mut by_project = HashMap::new();
        by_project.insert(
            "a".to_string(),
            vec![version("a1", "a", &["1.21.4"], vec![req("c")])],
        );
        by_project.insert(
            "b".to_string(),
            vec![version("b1", "b", &["1.21.4"], vec![req("c")])],
        );
        by_project.insert(
            "c".to_string(),
            vec![version("c1", "c", &["1.21.4"], vec![])],
        );
        let resolver = MapResolver { by_project };

        let root = version("root1", "root", &["1.21.4"], vec![req("a"), req("b")]);
        let res = resolve(&resolver, root, "1.21.4", "fabric").await.unwrap();

        let projects: Vec<&str> = res
            .to_install
            .iter()
            .map(|v| v.project_id.as_str())
            .collect();
        assert_eq!(projects[0], "root");
        assert_eq!(res.to_install.len(), 4, "root + a + b + c, c only once");
        assert_eq!(projects.iter().filter(|p| **p == "c").count(), 1);
    }

    #[tokio::test]
    async fn records_optional_and_incompatible_without_following_them() {
        let resolver = MapResolver {
            by_project: HashMap::new(),
        };
        let root = version(
            "r1",
            "root",
            &["1.21.4"],
            vec![
                Dependency {
                    dependency_type: DependencyType::Optional,
                    ..req("nice-to-have")
                },
                Dependency {
                    dependency_type: DependencyType::Incompatible,
                    ..req("conflicts")
                },
                Dependency {
                    dependency_type: DependencyType::Embedded,
                    ..req("bundled")
                },
            ],
        );
        let res = resolve(&resolver, root, "1.21.4", "fabric").await.unwrap();
        assert_eq!(res.to_install.len(), 1);
        assert_eq!(res.optional, vec!["nice-to-have"]);
        assert_eq!(res.incompatible, vec!["conflicts"]);
    }

    #[tokio::test]
    async fn missing_required_build_is_an_error() {
        let resolver = MapResolver {
            by_project: HashMap::new(),
        };
        let root = version("r1", "root", &["1.21.4"], vec![req("gone")]);
        let err = resolve(&resolver, root, "1.21.4", "fabric")
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Dependency(_)));
    }

    #[test]
    fn query_encoder_leaves_path_alone() {
        let got = urlencode_query("https://x/y?loaders=[\"fabric\"]&game_versions=[\"1.21.4\"]");
        assert_eq!(
            got,
            "https://x/y?loaders=%5B%22fabric%22%5D&game_versions=%5B%221.21.4%22%5D"
        );
    }
}
