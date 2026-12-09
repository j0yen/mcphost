//! The `mcphost` binary: CLI entry point that wires the database, kinds and servers.

use std::path::PathBuf;
use std::sync::Arc;

use clap::{CommandFactory, Parser, Subcommand};
use mcphost::db::Db;
use mcphost::kinds::KindRegistry;
use mcphost::kinds::python::PythonKind;
use mcphost::secrets::SecretBox;
use mcphost::state::AppState;

#[derive(Parser)]
#[command(
    name = "mcphost",
    version,
    about = "One MCP endpoint an agent can join and administer without a human"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the streamable-HTTP MCP server.
    Serve {
        /// Enable the P1 registry-publish feature (`host.registry_publish`,
        /// `GET /.well-known/mcp/<namespace>/server.json`) and name the
        /// registry API's base URL, e.g.
        /// `https://registry.modelcontextprotocol.io`. Off by default (PRD
        /// requirement 15's feature flag). Also settable via
        /// `$MCPHOST_REGISTRY_URL`; this flag takes precedence.
        #[arg(long)]
        registry_url: Option<String>,
        /// PRD-mcphost-graceful-drain-contract R6: print `MCPHOST_DRAIN_S`
        /// resolved (default 20, capped at 55) and exit 0, so the deploy
        /// tool derives `TimeoutStopSec` from the binary.
        #[arg(long)]
        print_drain_bound: bool,
    },
    /// Apply pending database migrations and exit.
    Migrate {
        /// PRD-mcphost-migration-safety requirement 2: instead of applying
        /// migrations to the live database, copy it, apply pending
        /// migrations to the copy, then prove `--previous`'s binary can
        /// still run against the migrated copy (initialize, tools/list, a
        /// control-plane tools/call, and /healthz). Exits 0 on success, 4
        /// naming the failing step otherwise. The live database is never
        /// touched.
        #[arg(long)]
        check_compat: bool,
        /// Path to the previous release's `mcphost` binary. Required with
        /// `--check-compat`.
        #[arg(long)]
        previous: Option<PathBuf>,
        /// The sqlite file to check against `--check-compat`. Defaults to
        /// `$MCPHOST_DATA_DIR/mcphost.db` (the normal live database path).
        #[arg(long)]
        db: Option<PathBuf>,
        /// PRD-mcphost-compat-check-unprivileged: the unprivileged user
        /// the previous release's child process should run as, when this
        /// process's own real uid is 0 (`mcphost-deploy` runs
        /// `--check-compat` over ssh as root). Ignored when this process
        /// isn't root. With no `--run-as` and real uid 0, defaults to the
        /// live `--db` file's own owner -- the same unprivileged user
        /// every documented deployment of mcphost (systemd **user**
        /// units) already runs the live service as.
        #[arg(long)]
        run_as: Option<String>,
        /// PRD-mcphost-migration-refusal-contract R1/R2: with
        /// `--check-compat`, write the machine-readable `CompatReport` JSON
        /// here. Exit codes then: 0 ok, 3 incompatible, 4 the previous
        /// binary never came up, 5 the report could not be written, 2
        /// usage. Without it the one-line output and exit 4 are unchanged.
        #[arg(long)]
        report: Option<PathBuf>,
        /// R4: print the JSON schema of the report and exit (the committed
        /// `docs/compat-report.schema.json` is exactly this output).
        #[arg(long)]
        print_report_schema: bool,
        /// Fixture seam for tests: apply this directory's `*.sql` files to
        /// the scratch copy after this release's own migrations.
        #[arg(long, hide = true)]
        extra_migrations_dir: Option<PathBuf>,
    },
    /// Print the version and exit.
    Version,
    /// PRD-mcphost-sandbox-ready P2 requirement 9 / AC10: run the sandbox
    /// self-test in-process and exit 0 (ready) or 1 (unready), printing the
    /// same detail line `/healthz` would show -- for a shell on the host,
    /// without hitting the HTTP surface.
    SandboxCheck,
    /// PRD-mcphost-metered-overage: offline billing-related subcommands.
    Billing {
        #[command(subcommand)]
        action: BillingCommand,
    },
    /// PRD-mcphost-db-maintenance-window: the daily database and disk
    /// hygiene window.
    Maintenance {
        #[command(subcommand)]
        action: MaintenanceCommand,
    },
    /// PRD-mcphost-golden-signals-self-probe: golden-signal tooling.
    Signals {
        #[command(subcommand)]
        action: SignalsCommand,
    },
    /// PRD-mcphost-tenant-attribution P0 requirement 4 (AC5): signups ->
    /// published -> first successful call -> returned -> hit the daily
    /// cap -> upgraded, split real (`source_class = external`) from
    /// synthetic -- an admin CLI report on the box, same binary, reading
    /// only the `tenants`/`tools`/`calls` tables. Meant to run ad hoc or
    /// from the measure job after each run (technical considerations).
    Funnel {
        /// Only tenants that signed up on or after this UTC date
        /// (`YYYY-MM-DD`). Unset reports on every tenant.
        #[arg(long)]
        since: Option<String>,
        /// Window, in days, of the per-surface report (`by_surface` /
        /// `probe`); defaults to 7.
        #[arg(long)]
        days: Option<i64>,
        /// Print one install surface's five stages as a table (an id from
        /// `install_links::SURFACES`, or `other`); an unknown id exits 2.
        #[arg(long)]
        surface: Option<String>,
        /// Print the report as JSON instead of the default text table.
        #[arg(long)]
        json: bool,
    },
    /// PRD-mcphost-feedback-tool-and-ledger requirement 7: read the
    /// `feedback` ledger on the host. Never prints `ip_hash`.
    Feedback {
        #[command(subcommand)]
        action: FeedbackCommand,
    },
    /// PRD-mcphost-example-manifest-contract: validate the `examples/*/
    /// example.toml` manifests. Needs no DB and no sandbox.
    Examples {
        /// The examples directory. Defaults to `examples` relative to the
        /// current directory (run from the repo root).
        #[arg(long, global = true, default_value = "examples")]
        dir: PathBuf,
        #[command(subcommand)]
        action: ExamplesCommand,
    },
    /// PRD-mcphost-surface-fluidity requirement 4 (AC5): regenerate
    /// `www/llms.txt`'s generated `## Tools` section from the same
    /// descriptors `tools/list` serves, so the two can never drift the way
    /// the 2026-09-09 audit found (14 documented vs 18 live). Needs no DB
    /// and no sandbox: the tool name set is independent of which optional
    /// kinds (http/python) are registered, so this always builds against
    /// `KindRegistry::with_builtin()` (echo only).
    LlmsTxt {
        /// Exit 1 without writing if the file is stale, instead of
        /// rewriting it -- same convention as `scripts/gen-llms-full.sh
        /// --check`, for a pre-commit/CI gate.
        #[arg(long)]
        check: bool,
        /// Path to the llms.txt file to update. Defaults to `www/llms.txt`
        /// relative to the current directory (run from the repo root).
        #[arg(long)]
        path: Option<PathBuf>,
        /// PRD-mcphost-docs-external-links-resolve R3: README to render the
        /// `<!-- clients:start/end -->` block into. Defaults to `README.md`.
        #[arg(long)]
        readme: Option<PathBuf>,
        /// The client list rendered into both files. Defaults to
        /// `docs/clients.toml`.
        #[arg(long)]
        clients: Option<PathBuf>,
    },
    /// PRD-mcphost-retry-policy-table-generated R4: render `RETRY_POLICY` into
    /// `www/llms.txt` (`## Retry policy`), `docs/errors.md` and
    /// `www/retry_policy.json`. `--check` exits 1, writing nothing, naming
    /// every file that has drifted. Needs no DB and no sandbox.
    RetryPolicy {
        #[arg(long)]
        check: bool,
        /// Defaults to `www/llms.txt`.
        #[arg(long)]
        llms: Option<PathBuf>,
        /// Defaults to `docs/errors.md`.
        #[arg(long)]
        errors_doc: Option<PathBuf>,
        /// Defaults to `www/retry_policy.json`.
        #[arg(long)]
        json: Option<PathBuf>,
    },
    /// PRD-mcphost-server-capabilities-from-registry requirement 4: print
    /// the generated `## Capabilities` section (`--doc`: the whole
    /// `docs/protocol/capabilities.md`) for `scripts/generated-docs-check.sh`.
    CapabilitiesSection {
        #[arg(long)]
        doc: bool,
    },
    /// PRD-mcphost-resources-for-tenant-data requirement 1: print
    /// `docs/protocol/resources.md`, generated from `RESOURCE_TEMPLATES`.
    ResourcesDoc,
    /// PRD-mcphost-delegation-recipes-and-quickstart requirement 5: print the
    /// README's `<!-- quickstart-recipe:sub_agent_key -->` block for
    /// `scripts/generated-docs-check.sh`.
    RecipeSection,
    /// PRD-mcphost-prompts-from-published-tools requirement 5: print
    /// `docs/protocol/prompts.md`, rendered from `recipe_prompts()`.
    PromptsSection,
    /// PRD-mcphost-sampling-from-tools R1/AC7 (seed SDB): print the marked
    /// `<!-- mcphost-bridge-modules:start/end -->` block `docs/sandbox-api.md`
    /// carries (`kinds::python::render_bridge_docs_block`, markers included)
    /// for `scripts/generated-docs-check.sh`.
    BridgeDocsBlock,
    /// Print the marked `<!-- mcphost-signup-args:start/end -->` block
    /// `plugin/skills/mcphost/SKILL.md` and `www/skill.md` carry
    /// (`control::render_signup_args_block`, markers included) for
    /// `scripts/signup-args-doc-check.sh`.
    SignupArgsBlock,
    /// PRD-mcphost-plugin-skill-generated-from-registry: render the marked
    /// sections of `plugin/skills/mcphost/SKILL.md` from the host's own
    /// registries. Needs no DB and no sandbox.
    SkillGen {
        /// Render one section only: `verbs`, `limits`, `errors` or `devloop`.
        #[arg(long)]
        section: Option<String>,
        /// Write the plugin skill (and `www/skill.md`, byte-equal) instead of
        /// checking them: without it, exit 1 naming the first stale line.
        #[arg(long)]
        write: bool,
        /// The skill file. Defaults to `plugin/skills/mcphost/SKILL.md`.
        #[arg(long)]
        file: Option<PathBuf>,
        /// The published copy. Defaults to `www/skill.md` (none when `--file` is given).
        #[arg(long)]
        www: Option<PathBuf>,
        /// Render `verbs` from this host's own `tools/list` (its MCP url)
        /// instead of the registry, to diff a deployed skill against it.
        #[arg(long)]
        url: Option<String>,
        /// Tenant key for `--url`, so `tools/list` shows every verb.
        #[arg(long, env = "MCPHOST_TENANT_KEY", hide_env_values = true)]
        key: Option<String>,
    },
    /// PRD-mcphost-first-hour-support-surface requirement 3 (AC4):
    /// regenerate `docs/plans.md` from `billing::plans_from_catalog` over
    /// `PlanCatalog::default_catalog()` -- the exact data `billing.plans`
    /// and `/plans.json` serve. Same `--check`-without-writing convention
    /// as `LlmsTxt` above.
    GenDocs {
        /// Exit 1 without writing if `docs/plans.md` is stale, instead of
        /// rewriting it.
        #[arg(long)]
        check: bool,
        #[command(subcommand)]
        target: Option<GenDocsTarget>,
        /// Only the `## Contract` blocks of `docs/kinds/*.md`
        /// (`scripts/kind-contract-doc-check.sh`).
        #[arg(long)]
        kinds_only: bool,
        /// PRD-mcphost-tool-directory-format R4: render `docs/tool-directory.md`
        /// from `tool_publish_props` and every kind's `known_spec_fields`
        /// (with `--check`, exit 1 naming the first differing line).
        #[arg(long)]
        tool_directory: bool,
    },
    /// PRD-mcphost-tool-directory-format: a tool as a directory
    /// (`tool.toml` + `tool.py`/`tool.wasm` + `tests/`).
    Tool {
        #[command(subcommand)]
        action: ToolCommand,
    },
    /// PRD-mcphost-dev-emulator: run a tool directory locally through the
    /// host's own kinds and error mappers.
    Dev {
        dir: PathBuf,
        /// Run python without bubblewrap; every response then carries
        /// `emulator.sandbox = "none"`.
        #[arg(long)]
        no_sandbox: bool,
        /// Plan whose ceilings apply (`free` or `pro`).
        #[arg(long, default_value = "free")]
        plan: String,
        /// Port for `http://127.0.0.1:<port>/mcp` (0 picks a free one).
        #[arg(long, default_value_t = 7390)]
        port: u16,
        /// Run one call (`--call <tool> <json>`), print the envelope as JSON
        /// and exit 0, or 1 on an error envelope.
        #[arg(long, num_args = 2, value_names = ["TOOL", "JSON"])]
        call: Vec<String>,
    },
    /// PRD-mcphost-push-from-directory: publish a tool directory to a tenant.
    Push {
        dir: PathBuf,
        /// Tenant URL (`/u/<secret>/mcp`); falls back to `$MCPHOST_URL`.
        #[arg(long)]
        url: Option<String>,
        /// Print one JSON object instead of the text line.
        #[arg(long)]
        json: bool,
        /// Create a throwaway tenant first; its URL goes to
        /// `$XDG_CONFIG_HOME/mcphost/tenant.url` (0600), never to stdout.
        #[arg(long)]
        signup: bool,
        /// Re-push whenever the directory changes; an unchanged push is silent.
        #[arg(long)]
        watch: bool,
    },
    /// PRD-mcphost-call-cli-from-contract: call a host tool from the shell.
    /// The subcommands and flags come from the embedded contract
    /// (`mcphost call --list`); handled before this parser runs.
    Call {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// PRD-mcphost-openapi-for-rest-facade requirement 6: generated REST
    /// artifacts (`mcphost gen openapi`).
    Gen {
        #[command(subcommand)]
        target: GenTarget,
    },
    /// PRD-mcphost-host-tool-deprecation requirement 1 (P0, AC1): the
    /// `host.*`/`billing.*` tool surface as a versioned contract.
    Contract {
        #[command(subcommand)]
        action: ContractCommand,
    },
    /// PRD-mcphost-oauth-conformance-harness requirement 3: runs the same
    /// OAuth scenario table the gate's `oauthconf_*` tests run in-process,
    /// against a live MCP URL.
    OauthProbe {
        /// The MCP endpoint to probe, e.g. `https://mcphost.dev/mcp`.
        #[arg(long)]
        url: String,
        /// Only run the named scenario(s) (repeatable); default runs every
        /// scenario in `tests/oauthconf/scenarios.toml`.
        #[arg(long = "scenario")]
        scenario: Vec<String>,
        /// requirement 7: `claude|chatgpt|cursor|vscode|claude-code`.
        /// Validated eagerly; not yet consulted by any scenario in this
        /// PRD's own scenario table (every family that would use it reads
        /// `unsupported` before an authorize request is ever built) --
        /// accepted now for the authorize-capable scenarios a future
        /// feature PRD adds.
        #[arg(long)]
        client: Option<String>,
        /// requirement 3: names an env var holding the consent form's key
        /// or claim code. Not yet consulted for the same reason as
        /// `--client` above -- no scenario in this PRD's own table reaches
        /// a `consent` step against this host.
        #[arg(long = "consent-key-env")]
        consent_key_env: Option<String>,
        /// Print the verdict table as JSON instead of a plain-text table.
        #[arg(long)]
        json: bool,
        /// Write a markdown receipt (goal 3) to this path.
        #[arg(long)]
        receipt: Option<PathBuf>,
    },
    /// PRD-mcphost-enterprise-managed-auth AC5 / success metrics: runs the
    /// harness's `wif` scenario family (`expired-assertion`,
    /// `wrong-audience`, `scope-rejected`, `grant-fallback`; see
    /// `oauthclient.rs`) against a live authorization server, printing one
    /// JSON report line per scenario and exiting 1 if any scenario fails.
    /// Distinct from `OauthProbe` above (PRD-mcphost-oauth-conformance-harness's
    /// scenario table), which owns the `oauth-probe` name already.
    WifProbe {
        /// The authorization server's base URL, e.g. `https://mcphost.dev`.
        #[arg(long)]
        base_url: String,
        /// The per-tenant resource URI under test, e.g.
        /// `https://mcphost.dev/t/acme/mcp`.
        #[arg(long)]
        resource: String,
        /// The trusted issuer already registered for this resource's
        /// tenant via `host.oauth.trusted_issuer_set`.
        #[arg(long)]
        issuer: String,
        /// That issuer's registered `client_id`.
        #[arg(long)]
        client_id: String,
        /// The `kid` the issuer's JWKS publishes for the keypair below.
        #[arg(long)]
        kid: String,
        /// Path to the PEM-encoded EC private key matching `kid` -- the
        /// probe signs its own test assertions with it.
        #[arg(long)]
        priv_pem_file: PathBuf,
        /// The tenant's own API key, used only for `grant-fallback`'s
        /// consent step (never for the assertion-based scenarios).
        #[arg(long)]
        tenant_key: String,
    },
    /// PRD-mcphost-funnel-truth: offline `mcphost admin <action>`
    /// subcommands -- distinct from the MCP-tool `admin.*` surface
    /// (`admin.rs`), which needs a running server and a bearer key; these
    /// run against the data dir directly, same convention as `Funnel`
    /// above.
    Admin {
        #[command(subcommand)]
        action: AdminCommand,
    },
    /// PRD-mcphost-registry-listing P0 requirement 1 (AC1/AC2): prints the
    /// public MCP registry `server.json` entry built from `Cargo.toml` and
    /// `$MCPHOST_PUBLIC_URL`. `--write <path>` writes it instead of
    /// printing; `--check` compares a committed file (default
    /// `registry/server.json`) against a fresh render and exits non-zero
    /// with a diff on drift -- except in the committed file's `version`
    /// field, which a release land bumps after this file is committed
    /// (see `mcphost::registry_manifest::matches_ignoring_version`); the
    /// registry workflow regenerates the file with `--write` at tag time,
    /// so the published entry still carries the real version.
    RegistryManifest {
        /// Write the rendered manifest to this path instead of printing it.
        #[arg(long)]
        write: Option<PathBuf>,
        /// Compare the committed file against a fresh render, ignoring
        /// the `version` field; exit 1 and print a diff if anything else
        /// differs, without writing.
        #[arg(long)]
        check: bool,
        /// The file `--check` compares against. Defaults to
        /// `registry/server.json`.
        #[arg(long)]
        path: Option<PathBuf>,
        /// PRD-mcphost-registry-entry-one-source: compare the public
        /// registry's published version to the live endpoint's
        /// `initialize -> serverInfo.version`. Prints
        /// `registry=<v> live=<v> remotes=<url> drift=<yes|no|unknown>`;
        /// exit 0 no drift, 3 drift, 2 unknown (a side unreachable).
        #[arg(long)]
        live: bool,
        /// The public URL `--live` probes (`<U>/mcp`). Defaults to
        /// `$MCPHOST_PUBLIC_URL`, else `https://mcphost.dev`.
        #[arg(long)]
        public_url: Option<String>,
        /// Validate the committed file (`--path`, default
        /// `registry/server.json`) against the pinned schema plus the
        /// "must name a remote" rule; exit 1 on failure.
        #[arg(long)]
        validate: bool,
        /// With `--live`: print `{registry_version, live_version, remotes,
        /// drift, checked_at}` JSON instead of the drift line.
        #[arg(long, requires = "live")]
        json: bool,
    },
    /// PRD-mcphost-launch-check-generated: run the `host` probes in
    /// `launch/items.toml` and print one green/red line per item (`joe`
    /// items print as `manual:`). Exits 0 whatever the probes say; 2 when
    /// the TOML is unreadable.
    LaunchCheck {
        /// Items file. Defaults to `launch/items.toml`.
        #[arg(long)]
        items: Option<PathBuf>,
        /// Only items of this wave.
        #[arg(long)]
        wave: Option<u8>,
        /// Only the item with this id.
        #[arg(long)]
        only: Option<String>,
        /// Print `{items, green, total, wave, checked_at}` instead of lines.
        #[arg(long)]
        json: bool,
        /// Also write the `--json` body to `<dir>/launch-check-<UTC date>.json`
        /// (an earlier run that day is kept as `…-<date>.1.json`).
        #[arg(long)]
        out: Option<PathBuf>,
        /// README whose external links become `readme-link-<host>` rows.
        /// Defaults to `README.md`; a missing file adds no rows.
        #[arg(long)]
        readme: Option<PathBuf>,
        /// Write the checklist markdown from the rows instead of probing.
        #[arg(long)]
        render: bool,
        /// With `--render`: write nothing; exit 1 naming the checklist when
        /// it differs from a fresh render.
        #[arg(long, requires = "render")]
        check: bool,
        /// The checklist file. Defaults to `docs/launch/wave1-checklist.md`.
        #[arg(long)]
        checklist: Option<PathBuf>,
    },
    /// PRD-mcphost-help-search-tool-b R6: the `host.help.search` hits for a
    /// query, from the same embedded index the tool reads.
    HelpSearch {
        /// What you are stuck on: a tool name, an error code, an import line.
        q: String,
        /// Only search the page of this registered kind.
        #[arg(long)]
        kind: Option<String>,
        /// Print the tool's JSON instead of a readable list.
        #[arg(long)]
        json: bool,
    },
    /// PRD-mcphost-docs-examples-executed-nightly: the docs' tagged fences
    /// as an executable corpus (`classify`, `extract`, `run`).
    DocsExamples {
        #[command(subcommand)]
        action: DocsExamplesCommand,
    },
    /// PRD-mcphost-chatgpt-submission-pack: writes everything the ChatGPT
    /// Apps submission form asks for (`metadata.json`, `icon-64.png`,
    /// reviewer notes, screenshot list) into `<dir>` from the same
    /// constants `registry-manifest` reads. With `--check`, writes nothing:
    /// compares `<dir>` (the committed `submission/chatgpt/`) against a
    /// fresh render and exits 1 naming each drifted file.
    SubmissionPack {
        /// Output directory (or, with `--check`, the committed pack).
        #[arg(long, value_name = "DIR")]
        chatgpt: PathBuf,
        /// Compare `<dir>` against a fresh render instead of writing.
        #[arg(long)]
        check: bool,
    },
}

#[derive(Subcommand)]
enum DocsExamplesCommand {
    /// Print one `<path>:<line> runnable|fragment|prose` line per fenced
    /// block of the file (default `www/llms-full.txt`).
    Classify {
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Execute every corpus example against a host, print `<id> pass|fail|skip`
    /// per example and a summary line, and write `<artifact-dir>/<date>.json`.
    /// Exit 1 on any failure, 2 when the host is unreachable.
    Run {
        /// The host's base URL or `/mcp` endpoint.
        #[arg(long, alias = "live")]
        url: String,
        /// Print the report as JSON instead of text lines.
        #[arg(long)]
        json: bool,
        /// Corpus file; defaults to `<root>/docs/examples.corpus.json`.
        #[arg(long)]
        corpus: Option<PathBuf>,
        #[arg(long)]
        root: Option<PathBuf>,
        /// Where the `<date>.json` artifact goes; defaults to
        /// `target/docs-examples`.
        #[arg(long)]
        artifact_dir: Option<PathBuf>,
    },
    /// Print a markdown file with an `<!-- executed: <id> <status> <date> -->`
    /// comment after each tagged fence the artifact has a result for
    /// (`scripts/gen-llms-full.sh` pipes every source page through this).
    Annotate {
        /// The page to annotate; also the path its fence ids are built from.
        #[arg(long)]
        path: PathBuf,
        /// A `run` artifact (`target/docs-examples/<date>.json`).
        #[arg(long)]
        artifact: PathBuf,
        #[arg(long)]
        root: Option<PathBuf>,
        #[arg(long)]
        corpus: Option<PathBuf>,
    },
    /// Write `docs/examples.corpus.json` from the tagged fences of
    /// `docs/**/*.md`; with `--check`, write nothing and exit 1 naming the
    /// drifted ids when the committed corpus differs.
    Extract {
        #[arg(long)]
        check: bool,
        /// Repo root holding `docs/`. Defaults to the current directory.
        #[arg(long)]
        root: Option<PathBuf>,
        /// Corpus file; defaults to `<root>/docs/examples.corpus.json`.
        #[arg(long)]
        corpus: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum FeedbackCommand {
    /// Print feedback rows, newest first, as a tab-separated table.
    List {
        /// Only rows newer than this age: `<n>s|m|h|d`, e.g. `24h`.
        #[arg(long)]
        since: Option<String>,
        /// Only rows of this kind (one of `FeedbackKind::ALL`).
        #[arg(long)]
        kind: Option<String>,
        /// Most rows to print.
        #[arg(long, default_value_t = 100)]
        limit: i64,
    },
}

#[derive(Subcommand)]
enum AdminCommand {
    /// P1 requirement 5 (AC5): labels every pre-existing `tenants`/
    /// `claim_email_events` row still at migration 0078's `'unknown'`
    /// default -- `fleet` where `source_class` already says so, `probe`
    /// where `created_unix` falls within 120s of a
    /// `$MCPHOST_DEPLOY_RELEASE_TIMESTAMPS` entry, else left `unknown`.
    /// Idempotent: a second run changes zero rows. Prints the counts
    /// changed and, per table, the post-run `funnel_origin` breakdown.
    BackfillOrigin,
}

#[derive(Subcommand)]
enum ToolCommand {
    /// Print the `host.tool_publish` payload for a tool directory.
    Pack {
        dir: PathBuf,
        /// Wrap the payload in a JSON-RPC `tools/call` body for bare `/mcp`.
        #[arg(long)]
        as_mcp_call: bool,
    },
    /// Write a payload (a file, or `-` for stdin) back to a tool directory.
    Unpack { payload: PathBuf, dir: PathBuf },
    /// Run the server's own spec validators over a tool directory.
    Lint { dir: PathBuf },
}

/// `mcphost gen-docs <target>`: a generated-docs family with its own flags.
#[derive(Subcommand, Debug)]
enum GenDocsTarget {
    /// PRD-mcphost-kind-docs-from-registry: render the marked blocks of
    /// `docs/kinds/<kind>.md` from each kind's `KindDoc`. No flag (or
    /// `--write`) rewrites the pages; `--check` exits 1 naming the stale
    /// page and block without writing.
    Kinds {
        #[arg(long)]
        check: bool,
        #[arg(long, conflicts_with = "check")]
        write: bool,
    },
}

#[derive(Subcommand)]
enum GenTarget {
    /// Write the OpenAPI 3.1 document `GET /openapi.json` serves to `--out`
    /// (default `docs/openapi.json`). With `--check`, write nothing and exit 1
    /// naming the file if it differs from the live document (`info.version`
    /// excepted: landing bumps it).
    Openapi {
        #[arg(long)]
        out: Option<PathBuf>,
        #[arg(long)]
        check: bool,
    },
    /// PRD-mcphost-python-sdk-generated: render client SDKs from the contract.
    Sdk {
        #[command(subcommand)]
        lang: SdkLang,
    },
}

#[derive(Subcommand)]
enum SdkLang {
    /// Write the `mcphost_sdk` Python package (pydantic v2 models, typed
    /// client, one exception per error code) into `--out` (default
    /// `sdk/python/mcphost_sdk`) from the embedded contract, or `--contract`.
    Python {
        #[arg(long)]
        out: Option<PathBuf>,
        #[arg(long)]
        contract: Option<PathBuf>,
    },
    /// PRD-mcphost-typescript-sdk-generated: write the `@mcphost/sdk` source
    /// tree (zod schemas, typed client, one error class per code) into
    /// `<--out>/src` (default `sdk/ts`) from the embedded contract, or
    /// `--contract`.
    Ts {
        #[arg(long)]
        out: Option<PathBuf>,
        #[arg(long)]
        contract: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum ContractCommand {
    /// Write (or, with `--check`, verify) `contracts/host-tools.v1.json`
    /// from the live tool registry -- same `--check`/write convention as
    /// `LlmsTxt` above. Needs no DB and no sandbox, same reason as
    /// `LlmsTxt`: `mcphost::api_contract::dump_contract` always builds
    /// against `KindRegistry::with_builtin()`.
    Dump {
        /// Exit 1 without writing if the committed file is stale, instead
        /// of rewriting it.
        #[arg(long)]
        check: bool,
        /// Path to the contract file to update. Defaults to
        /// `contracts/host-tools.v1.json` relative to the current
        /// directory (run from the repo root).
        #[arg(long)]
        path: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum ExamplesCommand {
    /// Validate every manifest without writing anything. Exit 2 naming the
    /// directory, field and reason of each failure.
    Check,
    /// Validate every manifest, then write `<dir>/index.json`. Nothing is
    /// written when any manifest fails (exit 2).
    Index,
    /// Print the JSON schema of `example.toml`, with the use-case and
    /// client vocabularies inlined, to stdout.
    Schema,
    /// PRD-mcphost-example-proof-nightly-and-hide R1: run every embedded
    /// example's proof against a live host. With `--report`, post each
    /// verdict through `admin.example_proof_report` (needs
    /// `$MCPHOST_ADMIN_KEY`). Exit 0 iff every proof passed.
    Prove {
        /// The MCP endpoint the proofs run against, e.g. https://mcphost.dev/mcp.
        #[arg(long, required_unless_present = "list_contract")]
        live: Option<String>,
        /// Print the spawn contract every proof must accept and exit.
        #[arg(long)]
        list_contract: bool,
        /// Run one example only.
        #[arg(long)]
        only: Option<String>,
        /// Post each verdict to the host.
        #[arg(long)]
        report: bool,
        /// Print the names that would run and execute nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// PRD-mcphost-example-from-published-tool R5: work with tenant example
    /// proposals. Needs `$MCPHOST_ADMIN_KEY` and `gh` on PATH.
    Proposals {
        #[command(subcommand)]
        action: ProposalsCommand,
    },
}

#[derive(Subcommand)]
enum ProposalsCommand {
    /// Write every approved proposal into a clone as `examples/<name>/`
    /// (index regenerated), commit it on its own branch, open one PR per
    /// proposal with `gh pr create`, and mark the proposal merged once the
    /// PR URL is recorded.
    Pull {
        /// The clone of the repo to write into (clean working tree).
        #[arg(long)]
        repo: PathBuf,
        /// Host base URL.
        #[arg(long, env = "MCPHOST_URL", default_value = "https://mcphost.dev")]
        url: String,
        /// One branch per proposal is the only mode; the flag is accepted
        /// for the spelling the PRD gave.
        #[arg(long)]
        approve_branch: bool,
    },
}

#[derive(Subcommand)]
enum MaintenanceCommand {
    /// Run the maintenance window now (`db_maintenance` then `log_rotate`),
    /// honouring the backup lock and the per-action rate limit.
    Run {
        /// Print the plan with the current `before` values and write two
        /// `would_run` rows; change no file or pragma.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand)]
enum SignalsCommand {
    /// Feed a recorded `{"ts","signal","value"}` JSONL file through the
    /// compiled `heal.toml` band logic and print each breach (with its
    /// `since`) and clear.
    Replay {
        /// The samples file, one JSON object per line, in time order.
        path: PathBuf,
    },
}

#[derive(Subcommand)]
enum BillingCommand {
    /// Requirement 51: read pro tenants' unemitted `ok` calls, POST one
    /// Stripe meter event per tenant (chunked at 100 events/request), and
    /// advance the high-water mark only once every event in this run has
    /// been ledgered. Meant to run from `deploy/mcphost-emit-meter.timer`
    /// every five minutes; exits non-zero (leaving state untouched) on any
    /// POST failure.
    EmitMeter,
    /// PRD-mcphost-pricing-page-from-plan-table: print the built-in plan
    /// catalog as `/plans.json` would serve it (billing mode `off`), so
    /// `tests/www_pages.sh` can derive its pricing checks without a server.
    Plans,
    /// PRD-mcphost-pricing-page-from-plan-table R6: read Stripe's pro base
    /// price and metered price, print them beside the catalog's numbers,
    /// and exit 1 naming each field that differs. `skipped` (exit 0) when
    /// billing mode is off.
    PriceCheck,
}

fn env_or(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_string())
}

fn data_dir() -> PathBuf {
    PathBuf::from(env_or("MCPHOST_DATA_DIR", "./data"))
}

fn init_tracing() {
    let level = env_or("MCPHOST_LOG_LEVEL", "info");
    let filter = tracing_subscriber::EnvFilter::try_new(&level)
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .json()
        .with_env_filter(filter)
        .with_target(false)
        .init();
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // `mcphost call` builds its own clap tree from the embedded contract
    // (src/call_cli.rs), so it is dispatched before the derive parser sees
    // the argv.
    let argv: Vec<String> = std::env::args().collect();
    if argv.get(1).map(String::as_str) == Some("call") {
        std::process::exit(mcphost::call_cli::run(&argv[2..]).await);
    }
    let cli = Cli::parse();

    match cli.command {
        Command::Version => {
            println!("mcphost {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        // Dispatched to `call_cli::run` above, before this parser.
        Command::Call { .. } => Ok(()),
        Command::SandboxCheck => {
            // Deliberately no `init_tracing()`: this subcommand's contract
            // (AC10) is "prints the same detail line /healthz would show"
            // on stdout -- a JSON log line ahead of it (tracing's default
            // writer is stdout) would break a shell script's `$(mcphost
            // sandbox-check)` capture. Without a global subscriber
            // installed, `tracing::*!` calls elsewhere in this path are
            // simply no-ops, not an error.
            let python_kind = PythonKind::new(&data_dir());
            let status = python_kind.run_startup_selftest().await;
            println!("{}", status.detail);
            if status.ready {
                Ok(())
            } else {
                std::process::exit(1);
            }
        }
        Command::Migrate {
            check_compat,
            previous,
            db: db_path,
            run_as,
            report,
            print_report_schema,
            extra_migrations_dir,
        } => {
            if print_report_schema {
                print!("{}", mcphost::compat_report::report_schema_json());
                return Ok(());
            }
            init_tracing();
            if report.is_some() && !check_compat {
                eprintln!("mcphost migrate --report requires --check-compat");
                std::process::exit(mcphost::compat_report::EXIT_USAGE);
            }
            if check_compat {
                let Some(previous_bin) = previous else {
                    eprintln!("mcphost migrate --check-compat requires --previous <path>");
                    std::process::exit(2);
                };
                let live_db = db_path.unwrap_or_else(|| data_dir().join("mcphost.db"));
                if let Some(report_path) = report {
                    let inputs = mcphost::compat_check::CheckInputs {
                        live_db_path: &live_db,
                        previous_binary: &previous_bin,
                        run_as: run_as.as_deref(),
                        extra_migrations_dir: extra_migrations_dir.as_deref(),
                    };
                    let code =
                        mcphost::compat_check::run_cli_with_report(&inputs, &report_path).await;
                    std::process::exit(code);
                }
                match mcphost::compat_check::run(&live_db, &previous_bin, run_as.as_deref()).await
                {
                    Ok(()) => {
                        println!("check-compat: ok (previous release runs on the migrated schema)");
                        Ok(())
                    }
                    Err(failure) => {
                        eprintln!(
                            "check-compat: FAILED at step '{}': {}",
                            failure.step, failure.detail
                        );
                        std::process::exit(4);
                    }
                }
            } else {
                let db = Db::open(&data_dir())?;
                db.migrate().await?;
                tracing::info!("migrations applied");
                Ok(())
            }
        }
        Command::Maintenance { action } => match action {
            MaintenanceCommand::Run { dry_run } => {
                init_tracing();
                let db = mcphost::db::Db::open(&data_dir())?;
                db.migrate().await?;
                let report = mcphost::maintenance::run_window(&db, mcphost::state::now_unix(), dry_run).await?;
                for row in &report.rows {
                    println!(
                        "{} outcome={} before={} after={}",
                        row.action.as_str(),
                        row.outcome.as_str(),
                        row.before,
                        row.after
                    );
                }
                println!("next_unix={}", report.next_unix);
                Ok(())
            }
        },
        Command::Signals { action } => match action {
            SignalsCommand::Replay { path } => {
                let text = std::fs::read_to_string(&path)
                    .map_err(|e| anyhow::anyhow!("read {}: {e}", path.display()))?;
                let events = mcphost::signals::replay(&mcphost::signals::HealConfig::compiled(), &text)
                    .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
                for ev in &events {
                    println!("{}", mcphost::signals::render_event(ev));
                }
                Ok(())
            }
        },
        Command::Billing { action } => match action {
            BillingCommand::PriceCheck => {
                let billing_config = mcphost::billing::BillingConfig::from_env();
                let Some(secret_key) = billing_config.secret_key.clone() else {
                    println!("price-check: skipped (billing mode off: MCPHOST_STRIPE_SECRET_KEY is not set)");
                    return Ok(());
                };
                let http_client = reqwest::Client::builder()
                    .timeout(std::time::Duration::from_secs(10))
                    .build()?;
                let client = mcphost::billing::StripeClient::new(http_client, secret_key);
                let catalog = mcphost::plans::PlanCatalog::load_or_init(
                    &mcphost::plans::PlanCatalog::path_from_env(&data_dir()),
                )?;
                match mcphost::billing::price_check(&client, &billing_config, &catalog).await {
                    Ok(report) => {
                        for line in &report.lines {
                            println!("{line}");
                        }
                        std::process::exit(report.exit_code());
                    }
                    Err(e) => {
                        eprintln!("price-check: {e}");
                        std::process::exit(2);
                    }
                }
            }
            BillingCommand::Plans => {
                let catalog = mcphost::plans::PlanCatalog::default_catalog();
                println!("{}", mcphost::billing::plans_from_catalog(&catalog, "off"));
                Ok(())
            }
            BillingCommand::EmitMeter => {
                init_tracing();
                let dir = data_dir();
                // Requirement 51: a timer overlap must not double-read the
                // same span -- held for the whole subcommand, dropped (and
                // so released) when this match arm returns.
                let _lock = match mcphost::metering::acquire_lock(&dir) {
                    Ok(lock) => lock,
                    Err(e) => {
                        eprintln!("emit-meter: {e}");
                        std::process::exit(3);
                    }
                };
                let db = Db::open(&dir)?;
                db.migrate().await?;
                let billing_config = mcphost::billing::BillingConfig::from_env();
                let Some(secret_key) = billing_config.secret_key.clone() else {
                    eprintln!("emit-meter: MCPHOST_STRIPE_SECRET_KEY is not set");
                    std::process::exit(2);
                };
                let http_client = reqwest::Client::builder()
                    .timeout(std::time::Duration::from_secs(10))
                    .build()?;
                let client = mcphost::billing::StripeClient::new(http_client, secret_key);
                let event_name = billing_config.meter_event_name().to_string();
                match mcphost::metering::run_once(&db, &client, &event_name).await {
                    Ok(outcome) => {
                        println!(
                            "emit-meter: batch {} sent {} event(s) across {} request(s) covering {} call(s)",
                            outcome.batch_id,
                            outcome.events_sent,
                            outcome.requests_sent,
                            outcome.calls_covered
                        );
                        Ok(())
                    }
                    Err(e) => {
                        eprintln!("emit-meter: {e}");
                        std::process::exit(1);
                    }
                }
            }
        },
        Command::Funnel { since, days, surface, json } => {
            // Deliberately no `init_tracing()`: same rationale as
            // `SandboxCheck` above -- this subcommand's whole contract is
            // stdout output a shell (or the measure job) parses, and a
            // JSON log line ahead of it would break `--json` output the
            // same way it would break `$(mcphost sandbox-check)`.
            let since_unix = match since.as_deref() {
                Some(s) => match mcphost::state::parse_date_ymd_unix(s) {
                    Some(u) => Some(u),
                    None => {
                        eprintln!("funnel: --since '{s}' is not a valid YYYY-MM-DD date");
                        std::process::exit(2);
                    }
                },
                None => None,
            };
            if let Some(want) = surface.as_deref() {
                let valid: Vec<&str> =
                    mcphost::install_links::SURFACES.iter().copied().chain(["other"]).collect();
                if !valid.contains(&want) {
                    eprintln!("funnel: unknown --surface '{want}'; valid ids: {}", valid.join(", "));
                    std::process::exit(2);
                }
            }
            let dir = data_dir();
            let db = Db::open(&dir)?;
            db.migrate().await?;
            let plans_path = mcphost::plans::PlanCatalog::path_from_env(&dir);
            let plans = mcphost::plans::PlanCatalog::load_or_init(&plans_path)?;
            let report = mcphost::funnel::compute(&db, &plans, since_unix).await?;
            let days = days.unwrap_or(7).clamp(1, 365);
            let (by_surface, probe, synthetic_excluded) =
                mcphost::funnel::surface_report(&db, mcphost::state::now_unix(), days).await?;
            if let (Some(want), false) = (surface.as_deref(), json) {
                let row = &by_surface[want];
                let cell = |k: &str| match &row[k] {
                    serde_json::Value::Null => "n/a".to_string(),
                    v => v.to_string(),
                };
                println!(
                    "{:<14} {:>9} {:>8} {:>10} {:>20} {:>11}",
                    "surface", "signed_up", "claimed", "published", "first_external_call", "day7_active"
                );
                println!(
                    "{:<14} {:>9} {:>8} {:>10} {:>20} {:>11}",
                    want,
                    cell("signed_up"),
                    cell("claimed"),
                    cell("published"),
                    cell("first_external_call"),
                    cell("day7_active"),
                );
            } else if json {
                let mut body = report.to_json();
                if let Some(obj) = body.as_object_mut() {
                    obj.extend(mcphost::funnel::origin_report(&db).await?);
                    obj.insert("by_surface".to_string(), by_surface);
                    obj.insert("probe".to_string(), probe);
                    obj.insert(
                        "progress_7d".to_string(),
                        mcphost::progress::compute(&db, mcphost::state::now_unix()).await?,
                    );
                    obj.insert("synthetic_excluded".to_string(), serde_json::json!(synthetic_excluded));
                    let (recipes, recipes_synthetic) =
                        mcphost::funnel::recipe_attempts_7d(&db, mcphost::state::now_unix()).await?;
                    obj.insert("recipe_attempts_7d".to_string(), recipes);
                    obj.insert("recipe_attempts_synthetic_7d".to_string(), serde_json::json!(recipes_synthetic));
                }
                println!("{}", serde_json::to_string(&body)?);
            } else {
                println!("by_surface (humans, last {days} d): {by_surface}");
                println!("probe (fleet/probe tenants, last 24 h): {probe}");
                for (label, stage) in [("real", &report.real), ("synthetic", &report.synthetic)] {
                    println!(
                        "{label}: signed_up={} published={} called={} returned={} hit_cap={} upgraded={} median_signup_to_first_call_secs={}",
                        stage.signed_up,
                        stage.published,
                        stage.called,
                        stage.returned,
                        stage.hit_cap,
                        stage.upgraded,
                        stage
                            .median_signup_to_first_call_secs
                            .map(|v| v.to_string())
                            .unwrap_or_else(|| "n/a".to_string()),
                    );
                }
            }
            Ok(())
        }
        Command::Feedback { action } => match action {
            FeedbackCommand::List { since, kind, limit } => {
                // No `init_tracing()`: stdout is the contract, as for `Funnel`.
                let age = match since.as_deref() {
                    Some(s) => match mcphost::feedback::parse_since(s) {
                        Some(a) => a,
                        None => {
                            eprintln!("feedback list: --since '{s}' is not <n>s|m|h|d");
                            std::process::exit(2);
                        }
                    },
                    None => i64::MAX / 2,
                };
                if let Some(k) = kind.as_deref()
                    && mcphost::feedback::FeedbackKind::parse(k).is_none()
                {
                    eprintln!("feedback list: unknown --kind '{k}'");
                    std::process::exit(2);
                }
                let db = Db::open(&data_dir())?;
                db.migrate().await?;
                let since_unix = mcphost::state::now_unix().saturating_sub(age);
                let rows = db.list_feedback_since(since_unix, kind, limit.clamp(1, 1000)).await?;
                print!("{}", mcphost::feedback::render_table(&rows));
                Ok(())
            }
        },
        Command::Admin { action } => match action {
            AdminCommand::BackfillOrigin => {
                // Deliberately no `init_tracing()`: same rationale as
                // `Funnel` above -- this subcommand's contract is plain
                // stdout a shell (or an operator) parses.
                let dir = data_dir();
                let db = Db::open(&dir)?;
                db.migrate().await?;
                let release_timestamps = mcphost::state::release_timestamps_from_env();
                let counts = db.backfill_funnel_origin(release_timestamps).await?;
                println!(
                    "backfill-origin: tenants changed={} claim_email_events changed={}",
                    counts.tenants_changed, counts.claim_email_events_changed
                );
                for (label, table) in [
                    ("tenants", mcphost::db::FunnelOriginTable::Tenants),
                    ("oauth_funnel_events", mcphost::db::FunnelOriginTable::OauthFunnelEvents),
                    ("claim_email_events", mcphost::db::FunnelOriginTable::ClaimEmailEvents),
                ] {
                    let by_origin = db.funnel_origin_counts(table).await?;
                    let breakdown = by_origin
                        .iter()
                        .map(|(origin, count)| format!("{origin}={count}"))
                        .collect::<Vec<_>>()
                        .join(" ");
                    println!("{label}: {breakdown}");
                }
                Ok(())
            }
        },
        Command::RegistryManifest { write, check, path, live, public_url, validate, json } => {
            // Deliberately no `init_tracing()`: same rationale as
            // `LlmsTxt`/`Funnel` above -- this subcommand's contract is
            // plain stdout (JSON, or a diff on stderr) plus an exit code.
            if validate {
                use mcphost::registry_manifest as rm;
                let path = path.unwrap_or_else(|| PathBuf::from(rm::MANIFEST_PATH));
                let load = |p: &std::path::Path| -> anyhow::Result<serde_json::Value> {
                    Ok(serde_json::from_str(&std::fs::read_to_string(p)?)?)
                };
                let result = load(&path)
                    .and_then(|e| Ok((e, load(std::path::Path::new(rm::SCHEMA_PATH))?)))
                    .map_err(|e| e.to_string())
                    .and_then(|(e, s)| rm::validate_entry(&e, &s));
                match result {
                    Ok(()) => {
                        println!("registry-manifest --validate: {} is schema-valid", path.display());
                        return Ok(());
                    }
                    Err(e) => {
                        eprintln!("registry-manifest --validate: {} failed: {e}", path.display());
                        std::process::exit(1);
                    }
                }
            }
            if live {
                let url = public_url
                    .unwrap_or_else(mcphost::registry_manifest::public_url_from_env);
                let report = mcphost::registry_manifest::live_check(
                    &url,
                    &mcphost::registry_manifest::registry_search_url_from_env(),
                )
                .await;
                if json {
                    let now = mcphost::state::rfc3339_now();
                    println!("{}", report.to_json(&now));
                } else {
                    println!("{}", report.line());
                }
                std::process::exit(report.exit_code());
            }
            let manifest = mcphost::registry_manifest::build_manifest(
                &mcphost::registry_manifest::public_url_from_env(),
            );
            let rendered = mcphost::registry_manifest::render(&manifest);
            if check {
                let path = path
                    .unwrap_or_else(|| PathBuf::from(mcphost::registry_manifest::MANIFEST_PATH));
                let committed = std::fs::read_to_string(&path).unwrap_or_default();
                if mcphost::registry_manifest::matches_ignoring_version(&committed, &rendered) {
                    println!(
                        "registry-manifest --check: {} is up to date (version-tolerant)",
                        path.display()
                    );
                    Ok(())
                } else {
                    let diff = mcphost::difftext::unified_diff(
                        &committed,
                        &rendered,
                        &path.display().to_string(),
                        "generated",
                    );
                    eprintln!(
                        "registry-manifest --check: {} is stale (run `mcphost registry-manifest --write {}`)\n{diff}",
                        path.display(),
                        path.display()
                    );
                    std::process::exit(1);
                }
            } else if let Some(write_path) = write {
                std::fs::write(&write_path, &rendered)?;
                println!("registry-manifest: wrote {}", write_path.display());
                Ok(())
            } else {
                print!("{rendered}");
                Ok(())
            }
        }
        Command::LaunchCheck { items, wave, only, json, out, readme, render, check, checklist } => {
            // Plain stdout + exit code, no tracing line (same contract as
            // `RegistryManifest`).
            let path = items.unwrap_or_else(|| PathBuf::from(mcphost::launch_check::ITEMS_PATH));
            let items = match mcphost::launch_check::load_items_file(&path) {
                Ok(items) => items,
                Err(e) => {
                    eprintln!("launch-check: {e}");
                    std::process::exit(2);
                }
            };
            let readme_path = readme.unwrap_or_else(|| PathBuf::from(mcphost::launch_check::README_PATH));
            let readme_text = std::fs::read_to_string(&readme_path).ok();
            let items = mcphost::launch_check::effective_items(items, readme_text.as_deref());
            if render {
                let rendered = mcphost::launch_check::render_checklist(&items);
                let target = checklist
                    .unwrap_or_else(|| PathBuf::from(mcphost::launch_check::CHECKLIST_PATH));
                if check {
                    let committed = std::fs::read_to_string(&target).unwrap_or_default();
                    if committed == rendered {
                        println!("launch-check --render --check: {} is up to date", target.display());
                        return Ok(());
                    }
                    let diff = mcphost::difftext::unified_diff(
                        &committed,
                        &rendered,
                        &target.display().to_string(),
                        "generated",
                    );
                    eprintln!(
                        "launch-check --render --check: {} is stale (run `mcphost launch-check --render`)\n{diff}",
                        target.display()
                    );
                    std::process::exit(1);
                }
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(&target, &rendered)?;
                println!("launch-check: wrote {}", target.display());
                return Ok(());
            }
            let results = mcphost::launch_check::run_items(&items, wave, only.as_deref());
            if let Some(dir) = out {
                let body = mcphost::launch_check::render_json(&results, wave);
                mcphost::launch_check::write_run_json(&dir, &body)?;
                if json {
                    print!("{body}");
                } else {
                    print!("{}", mcphost::launch_check::render_text(&results));
                }
            } else if json {
                print!("{}", mcphost::launch_check::render_json(&results, wave));
            } else {
                print!("{}", mcphost::launch_check::render_text(&results));
            }
            Ok(())
        }
        Command::SubmissionPack { chatgpt, check } => {
            // Plain stdout/stderr + exit code, no tracing line: same
            // contract as `RegistryManifest` above.
            let files = mcphost::submission_pack::render_pack(
                &mcphost::registry_manifest::public_url_from_env(),
                mcphost::submission_pack::shared_description(),
            );
            if check {
                let drifted = mcphost::submission_pack::check_pack(&chatgpt, &files);
                if drifted.is_empty() {
                    println!("submission-pack --check: {} is up to date", chatgpt.display());
                    Ok(())
                } else {
                    eprintln!(
                        "submission-pack --check: {} drifted: {} (run `mcphost submission-pack --chatgpt {}`)",
                        chatgpt.display(),
                        drifted.join(", "),
                        chatgpt.display()
                    );
                    std::process::exit(1);
                }
            } else {
                mcphost::submission_pack::write_pack(&chatgpt, &files)?;
                println!("submission-pack: wrote {} files to {}", files.len(), chatgpt.display());
                Ok(())
            }
        }
        Command::HelpSearch { q, kind, json } => {
            // No `init_tracing()`: stdout is the contract, like `Examples`.
            let kinds = mcphost::examples::registered_kinds();
            let mut args = serde_json::json!({"q": q});
            if let Some(kind) = kind {
                args["kind"] = serde_json::Value::String(kind);
            }
            match mcphost::help_search::call(&kinds, &args) {
                Ok(body) if json => {
                    println!("{body}");
                    Ok(())
                }
                Ok(body) => {
                    print!("{}", mcphost::help_search::render_text(&body));
                    Ok(())
                }
                Err(e) => {
                    eprintln!("help-search: {e}");
                    std::process::exit(2);
                }
            }
        }
        Command::Examples { dir, action } => {
            // No `init_tracing()`: plain stdout/exit-code contract, like
            // `LlmsTxt` below.
            let kinds = mcphost::examples::registered_kind_names();
            match action {
                ExamplesCommand::Check => match mcphost::examples::collect(&dir, &kinds) {
                    Ok(entries) => println!("examples check: {} examples", entries.len()),
                    Err(errs) => {
                        for e in &errs {
                            eprintln!("{e}");
                        }
                        std::process::exit(2);
                    }
                },
                ExamplesCommand::Schema => print!("{}", mcphost::examples::render_schema()),
                ExamplesCommand::Prove { live, list_contract, only, report, dry_run } => {
                    if list_contract {
                        print!("{}", mcphost::example_proofs::contract_text());
                        return Ok(());
                    }
                    let live = live.unwrap_or_default();
                    let admin_key = std::env::var("MCPHOST_ADMIN_KEY").ok().filter(|k| !k.is_empty());
                    if report && admin_key.is_none() {
                        eprintln!("examples prove: --report needs MCPHOST_ADMIN_KEY");
                        std::process::exit(2);
                    }
                    let opts = mcphost::example_proofs::RunOpts { url: live, only, report, dry_run, admin_key, files_dir: None };
                    match mcphost::example_proofs::run(&opts, &mut std::io::stdout()).await {
                        Ok((_, true)) => {}
                        Ok((_, false)) => std::process::exit(1),
                        Err(e) => {
                            eprintln!("examples prove: {e}");
                            std::process::exit(2);
                        }
                    }
                }
                ExamplesCommand::Proposals { action: ProposalsCommand::Pull { repo, url, approve_branch: _ } } => {
                    let Some(admin_key) = std::env::var("MCPHOST_ADMIN_KEY").ok().filter(|k| !k.is_empty()) else {
                        eprintln!("examples proposals pull: MCPHOST_ADMIN_KEY is unset");
                        std::process::exit(2);
                    };
                    let opts = mcphost::example_pull::Opts { repo, url, admin_key };
                    let (pulled, failed) = mcphost::example_pull::pull(&opts, &kinds).await;
                    for p in &pulled {
                        println!("proposal {} -> examples/{} on {}: {}", p.id, p.name, p.branch, p.pr_url);
                    }
                    println!("examples proposals pull: {} merged, {} failed", pulled.len(), failed.len());
                    for f in &failed {
                        eprintln!("{f}");
                    }
                    if !failed.is_empty() {
                        std::process::exit(1);
                    }
                }
                ExamplesCommand::Index => match mcphost::examples::write_index(&dir, &kinds) {
                    Ok(n) => println!("examples index: wrote {} ({n} examples)", dir.join(mcphost::examples::INDEX_FILE).display()),
                    Err(errs) => {
                        for e in &errs {
                            eprintln!("{e}");
                        }
                        std::process::exit(2);
                    }
                },
            }
            Ok(())
        }
        Command::PromptsSection => {
            print!("{}", mcphost::prompts::render_prompts_doc());
            Ok(())
        }
        Command::RetryPolicy { check, llms, errors_doc, json } => {
            // No `init_tracing()`: plain stdout/exit-code contract, like `LlmsTxt`.
            let llms = llms.unwrap_or_else(|| PathBuf::from("www/llms.txt"));
            let errors_doc = errors_doc.unwrap_or_else(|| PathBuf::from("docs/errors.md"));
            let json = json.unwrap_or_else(|| PathBuf::from("www/retry_policy.json"));
            let llms_existing = std::fs::read_to_string(&llms).unwrap_or_else(|e| {
                eprintln!("retry-policy: failed to read {}: {e}", llms.display());
                std::process::exit(2);
            });
            let llms_updated = mcphost::retry_policy::splice_into(&llms_existing, &mcphost::retry_policy::render_section());
            let files = [
                (llms, Some(llms_existing), llms_updated),
                (errors_doc, None, mcphost::retry_policy::render_doc()),
                (json, None, mcphost::retry_policy::render_json()),
            ];
            let mut stale = false;
            for (p, existing, updated) in files {
                let existing = existing.or_else(|| std::fs::read_to_string(&p).ok());
                if existing.as_deref() == Some(updated.as_str()) {
                    println!("retry-policy{}: {} is up to date", if check { " --check" } else { "" }, p.display());
                } else if check {
                    eprintln!("retry-policy --check: {} is stale (run `mcphost retry-policy`)", p.display());
                    stale = true;
                } else {
                    std::fs::write(&p, updated)?;
                    println!("retry-policy: regenerated {}", p.display());
                }
            }
            if stale {
                std::process::exit(1);
            }
            Ok(())
        }
        Command::CapabilitiesSection { doc } => {
            let text = if doc {
                mcphost::llms_txt::render_capabilities_doc()
            } else {
                mcphost::llms_txt::render_capabilities_section()
            };
            print!("{text}");
            if !doc {
                println!();
            }
            Ok(())
        }
        Command::ResourcesDoc => {
            print!("{}", mcphost::resources::render_resources_doc());
            Ok(())
        }
        Command::BridgeDocsBlock => {
            println!("{}", mcphost::kinds::python::render_bridge_docs_block());
            Ok(())
        }
        Command::SkillGen { section, write, file, www, url, key } => {
            // No `init_tracing()`: plain stdout/exit-code contract, like `LlmsTxt`.
            let kinds = KindRegistry::with_builtin();
            let fail = |msg: String| -> ! {
                eprintln!("skill-gen: {msg}");
                std::process::exit(2);
            };
            if let Some(url) = url {
                if write || section.as_deref().is_some_and(|s| s != "verbs") {
                    fail("--url renders only `--section verbs` and never writes".to_string());
                }
                match mcphost::skill_gen::render_verbs_from_url(&url, key.as_deref()).await {
                    Ok(block) => println!("{block}"),
                    Err(e) => fail(e),
                }
                return Ok(());
            }
            if let Some(section) = section.filter(|_| !write) {
                match mcphost::skill_gen::render_section(&section, &kinds, Some(&Cli::command())) {
                    Ok(block) => println!("{block}"),
                    Err(e) => fail(e),
                }
                return Ok(());
            }
            let www = match (&file, www) {
                (_, Some(w)) => Some(w),
                (None, None) => Some(PathBuf::from(mcphost::skill_gen::WWW_SKILL_PATH)),
                (Some(_), None) => None,
            };
            let file = file.unwrap_or_else(|| PathBuf::from(mcphost::skill_gen::PLUGIN_SKILL_PATH));
            let existing = std::fs::read_to_string(&file).unwrap_or_else(|e| fail(format!("failed to read {}: {e}", file.display())));
            let cli = Cli::command();
            let rendered = mcphost::skill_gen::render_file(&existing, mcphost::skill_gen::SECTIONS, &|s| {
                mcphost::skill_gen::render_section(s, &kinds, Some(&cli))
            })
            .unwrap_or_else(|e| fail(format!("{}: {e}", file.display())));
            if write {
                let mut targets = vec![file.clone()];
                targets.extend(www);
                for t in targets {
                    std::fs::write(&t, &rendered).unwrap_or_else(|e| fail(format!("failed to write {}: {e}", t.display())));
                }
                println!("skill-gen: wrote {}", file.display());
                return Ok(());
            }
            print!("{rendered}");
            let mut stale = false;
            if let Some((line, text)) = mcphost::skill_gen::first_difference(&existing, &rendered) {
                eprintln!("skill-gen: {} line {line} differs from the generated section: {text}", file.display());
                stale = true;
            }
            if let Some(w) = www {
                let published = std::fs::read_to_string(&w).unwrap_or_default();
                if let Some((line, text)) = mcphost::skill_gen::first_difference(&published, &rendered) {
                    eprintln!("skill-gen: {} line {line} differs from the rendered skill: {text}", w.display());
                    stale = true;
                }
            }
            if stale {
                eprintln!("skill-gen: run `mcphost skill-gen --write`");
                std::process::exit(1);
            }
            Ok(())
        }
        Command::SignupArgsBlock => {
            println!("{}", mcphost::control::render_signup_args_block());
            Ok(())
        }
        Command::RecipeSection => {
            println!("{}", mcphost::llms_txt::render_recipe_block(&mcphost::delegation_recipe::sub_agent_key()));
            Ok(())
        }
        Command::LlmsTxt { check, path, readme, clients } => {
            // Deliberately no `init_tracing()`: same rationale as
            // `SandboxCheck`/`Funnel` above -- this subcommand's contract is
            // plain stdout/exit-code, no JSON log line ahead of it.
            let path = path.unwrap_or_else(|| PathBuf::from("www/llms.txt"));
            let readme = readme.unwrap_or_else(|| PathBuf::from("README.md"));
            let clients_path = clients.unwrap_or_else(|| PathBuf::from("docs/clients.toml"));
            let read = |p: &PathBuf| {
                std::fs::read_to_string(p).unwrap_or_else(|e| {
                    eprintln!("llms-txt: failed to read {}: {e}", p.display());
                    std::process::exit(2);
                })
            };
            let clients_file = mcphost::clients::parse(&read(&clients_path)).unwrap_or_else(|e| {
                eprintln!("llms-txt: {} does not parse: {e}", clients_path.display());
                std::process::exit(2);
            });
            let kinds = KindRegistry::with_builtin();
            let section = mcphost::llms_txt::render_tools_section(&kinds);
            // (file, current content, regenerated content)
            let mut files = Vec::new();
            let existing = read(&path);
            let with_tools = mcphost::llms_txt::splice_into(&existing, &section);
            let domain_hint = mcphost::llms_txt::render_domain_hint_section(
                &mcphost::registry_manifest::public_url_from_env(),
            );
            let with_tools = mcphost::llms_txt::splice_domain_hint(&with_tools, &domain_hint);
            let with_tools = mcphost::llms_txt::splice_idempotency(
                &with_tools,
                &mcphost::llms_txt::render_idempotency_section(),
            );
            let with_tools =
                mcphost::llms_txt::splice_events(&with_tools, &mcphost::llms_txt::render_events_section());
            let with_tools =
                mcphost::llms_txt::splice_rest(&with_tools, &mcphost::llms_txt::render_rest_section());
            let with_tools =
                mcphost::notify::splice_section(&with_tools, &mcphost::notify::render_section());
            let with_tools = mcphost::llms_txt::splice_recipe_sections(
                &with_tools,
                &mcphost::llms_txt::render_scopes_section(&mcphost::scopes::catalog()),
                &mcphost::llms_txt::render_recipe(&mcphost::delegation_recipe::sub_agent_key()),
            );
            let with_tools = mcphost::llms_txt::splice_scope_verbs(
                &with_tools,
                &mcphost::llms_txt::render_scope_verbs_section(&kinds),
            );
            let with_clients = mcphost::clients::render_into(&with_tools, &clients_file).unwrap_or_else(|why| {
                eprintln!("llms-txt: {}: {why}", path.display());
                std::process::exit(2);
            });
            // PRD-mcphost-uptime-probe-recipe-green requirement 3: the uptime
            // section's plan numbers, rendered from `PlanCatalog::default_catalog()`.
            let with_clients =
                mcphost::uptime::render_spans_into(&with_clients, &mcphost::plans::PlanCatalog::default_catalog());
            files.push((path, existing, with_clients));
            let readme_existing = read(&readme);
            let readme_updated = mcphost::clients::render_into(&readme_existing, &clients_file).unwrap_or_else(|why| {
                eprintln!("llms-txt: {}: {why}", readme.display());
                std::process::exit(2);
            });
            let readme_updated = mcphost::llms_txt::splice_readme_recipe(
                &readme_updated,
                &mcphost::llms_txt::render_recipe_block(&mcphost::delegation_recipe::sub_agent_key()),
            );
            files.push((readme, readme_existing, readme_updated));
            let mut stale = false;
            for (p, existing, updated) in &files {
                if updated == existing {
                    println!("llms-txt{}: {} is up to date", if check { " --check" } else { "" }, p.display());
                } else if check {
                    eprintln!("llms-txt --check: {} is stale (run `mcphost llms-txt`)", p.display());
                    if mcphost::llms_txt::events_block(existing) != mcphost::llms_txt::events_block(updated) {
                        eprintln!("llms-txt --check: section `## Events` differs from src/events.rs");
                    }
                    stale = true;
                } else {
                    std::fs::write(p, updated)?;
                    println!("llms-txt: regenerated {}", p.display());
                }
            }
            if stale {
                std::process::exit(1);
            }
            Ok(())
        }
        Command::Push { dir, url, json, signup, watch } => {
            let opts = mcphost::push::Opts { dir, url, json, signup, watch };
            if opts.watch {
                std::process::exit(mcphost::push::watch(&opts).await);
            }
            let report = mcphost::push::push_once(&opts).await;
            std::process::exit(mcphost::push::emit(&report, opts.json));
        }
        Command::Dev { dir, no_sandbox, plan, port, call } => {
            let opts = mcphost::devserver::DevOpts { dir, no_sandbox, plan };
            let dev = match mcphost::devserver::Dev::open(&opts).await {
                Ok(dev) => dev,
                Err(e) => {
                    println!("{}", e.to_json());
                    std::process::exit(1);
                }
            };
            let [tool, args] = call.as_slice() else {
                println!("mcphost dev: sandbox={} plan={}", dev.stamp()["sandbox"].as_str().unwrap_or("?"), opts.plan);
                let dev = std::sync::Arc::new(dev);
                let (addr, task) = mcphost::devserver::serve(dev, port).await?;
                println!("mcphost dev: serving http://{addr}/mcp");
                let _ = task.await;
                return Ok(());
            };
            let args: serde_json::Value = match serde_json::from_str(args) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("mcphost dev: --call json: {e}");
                    std::process::exit(2);
                }
            };
            let out = dev.call(tool, args).await;
            println!("{out}");
            std::process::exit(i32::from(out.get("error").is_some()));
        }
        Command::Tool { action } => {
            // Plain stdout/exit-code, no `init_tracing()`, like `GenDocs`.
            let kinds = mcphost::kinds::production_registry();
            let result = match action {
                ToolCommand::Pack { dir, as_mcp_call } => mcphost::tooldir::pack(&dir)
                    .map(|p| if as_mcp_call { mcphost::tooldir::as_mcp_call(&p) } else { p }),
                ToolCommand::Unpack { payload, dir } => {
                    let text = if payload.as_os_str() == "-" {
                        std::io::read_to_string(std::io::stdin())?
                    } else {
                        std::fs::read_to_string(&payload)?
                    };
                    match serde_json::from_str::<serde_json::Value>(&text) {
                        Ok(v) => mcphost::tooldir::unpack(&v, &dir, &kinds)
                            .map(|files| serde_json::json!({"ok": true, "wrote": files})),
                        Err(e) => Err(mcphost::tooldir::TooldirError {
                            code: mcphost::errors::INVALID_SPEC,
                            message: format!("payload: not valid JSON: {e}"),
                            error_code: None,
                            data: serde_json::Value::Null,
                        }),
                    }
                }
                ToolCommand::Lint { dir } => mcphost::tooldir::lint(&dir, &kinds).map(|()| serde_json::json!({"ok": true})),
            };
            match result {
                Ok(v) => {
                    println!("{v}");
                    Ok(())
                }
                Err(e) => {
                    println!("{}", e.to_json());
                    std::process::exit(1);
                }
            }
        }
        Command::GenDocs { check, tool_directory: true, .. } => {
            let kinds = mcphost::kinds::production_registry();
            let path = std::path::Path::new(mcphost::tooldir::DOC_PATH);
            if check {
                let committed = std::fs::read_to_string(path).unwrap_or_default();
                match mcphost::tooldir::check_doc(&kinds, &committed) {
                    Ok(()) => println!("gen-docs --tool-directory --check: {} is up to date", path.display()),
                    Err(why) => {
                        eprintln!("gen-docs --tool-directory --check: {why}");
                        std::process::exit(1);
                    }
                }
            } else {
                std::fs::write(path, mcphost::tooldir::render_docs(&kinds))?;
                println!("gen-docs --tool-directory: wrote {}", path.display());
            }
            Ok(())
        }
        Command::GenDocs {
            target: Some(GenDocsTarget::Kinds { check, write }),
            ..
        } => {
            // PRD-mcphost-kind-docs-from-registry: plain stdout/exit-code,
            // no `init_tracing()`, like `GenDocs` below.
            let kinds = mcphost::kinds::production_registry();
            let plans = mcphost::plans::PlanCatalog::default_catalog();
            let write = write || !check;
            match mcphost::gendocs::run_kinds(std::path::Path::new("."), &kinds, &plans, write) {
                Ok(stale) if check && !stale.is_empty() => {
                    for s in &stale {
                        eprintln!("gen-docs kinds --check: {s}");
                    }
                    std::process::exit(1);
                }
                Ok(_) if check => {
                    println!("gen-docs kinds --check: docs/kinds/*.md are up to date");
                    Ok(())
                }
                Ok(_) => {
                    println!("gen-docs kinds: wrote docs/kinds/*.md");
                    Ok(())
                }
                Err(e) => {
                    eprintln!("gen-docs kinds: {e}");
                    std::process::exit(2);
                }
            }
        }
        Command::GenDocs { check, kinds_only: true, .. } => match mcphost::gendocs::run_kind_contracts(check) {
            Ok(true) => std::process::exit(1),
            Ok(false) => Ok(()),
            Err(e) => {
                eprintln!("gen-docs: {e}");
                std::process::exit(2);
            }
        },
        Command::GenDocs { check, .. } => {
            // Deliberately no `init_tracing()`: same rationale as `LlmsTxt`
            // above -- plain stdout/exit-code, no JSON log line.
            let kinds = KindRegistry::with_builtin();
            match mcphost::gendocs::run(check, &kinds) {
                Ok(stale) => {
                    if check {
                        if stale {
                            std::process::exit(1);
                        }
                        println!(
                            "gen-docs --check: {}, {} and {} are up to date",
                            mcphost::gendocs::PLANS_DOC_PATH,
                            mcphost::gendocs::PLANS_HTML_PATH,
                            mcphost::gendocs::TOOLS_DOC_PATH
                        );
                    } else {
                        println!(
                            "gen-docs: wrote {}, {} and {}",
                            mcphost::gendocs::PLANS_DOC_PATH,
                            mcphost::gendocs::PLANS_HTML_PATH,
                            mcphost::gendocs::TOOLS_DOC_PATH
                        );
                    }
                    Ok(())
                }
                Err(e) => {
                    eprintln!("gen-docs: {e}");
                    std::process::exit(2);
                }
            }
        }
        Command::Gen { target: GenTarget::Openapi { out, check } } => {
            // No `init_tracing()`: plain stdout/exit-code, like `LlmsTxt`.
            let out = out.unwrap_or_else(|| PathBuf::from(mcphost::openapi::DEFAULT_PATH));
            if check {
                match mcphost::openapi::check_committed(&out) {
                    Ok(()) => println!("gen openapi --check: {} is up to date", out.display()),
                    Err(why) => {
                        eprintln!("gen openapi --check: {why}");
                        std::process::exit(1);
                    }
                }
            } else {
                std::fs::write(&out, mcphost::openapi::render_committed())?;
                println!("gen openapi: wrote {}", out.display());
            }
            Ok(())
        }
        Command::Gen { target: GenTarget::Sdk { lang: SdkLang::Python { out, contract } } } => {
            let out = out.unwrap_or_else(|| PathBuf::from(mcphost::sdk_python::DEFAULT_OUT));
            let bytes = match contract {
                Some(p) => std::fs::read(&p)?,
                None => mcphost::call_cli::EMBEDDED_CONTRACT.to_vec(),
            };
            match mcphost::sdk_python::write(&out, &bytes) {
                Ok(files) => println!("gen sdk python: wrote {} files to {}", files.len(), out.display()),
                Err(why) => {
                    eprintln!("gen sdk python: {why}");
                    std::process::exit(1);
                }
            }
            Ok(())
        }
        Command::Gen { target: GenTarget::Sdk { lang: SdkLang::Ts { out, contract } } } => {
            let out = out.unwrap_or_else(|| PathBuf::from(mcphost::r#gen::sdk_ts::DEFAULT_OUT));
            let bytes = match contract {
                Some(p) => std::fs::read(&p)?,
                None => mcphost::call_cli::EMBEDDED_CONTRACT.to_vec(),
            };
            match mcphost::r#gen::sdk_ts::write(&out, &bytes) {
                Ok(files) => println!("gen sdk ts: wrote {} files to {}", files.len(), out.join("src").display()),
                Err(why) => {
                    eprintln!("gen sdk ts: {why}");
                    std::process::exit(1);
                }
            }
            Ok(())
        }
        Command::Contract { action } => match action {
            ContractCommand::Dump { check, path } => {
                // Deliberately no `init_tracing()`: same rationale as
                // `LlmsTxt` above -- this subcommand's contract is plain
                // stdout/exit-code, no JSON log line ahead of it.
                let path =
                    path.unwrap_or_else(|| PathBuf::from(mcphost::api_contract::DEFAULT_CONTRACT_PATH));
                let kinds = KindRegistry::with_builtin();
                let bytes = mcphost::api_contract::dump_contract_bytes(&kinds);
                if check {
                    let existing = std::fs::read(&path).unwrap_or_default();
                    // PRD-mcphost-declared-ordering-per-verb requirement 6 /
                    // AC7: a removed field or `order` variant, or a changed
                    // default order, is a breaking change unless
                    // `deprecations.json` (beside the contract) announces it
                    // with a valid lead time. Checked before the byte compare
                    // so a breaking change is named as one, not as "stale".
                    if let Ok(committed) = serde_json::from_slice::<serde_json::Value>(&existing) {
                        let ledger = mcphost::api_contract::load_deprecations(&path.with_file_name("deprecations.json"))?;
                        let live = mcphost::api_contract::dump_contract(&kinds);
                        let breaking = mcphost::api_contract::diff(&committed, &live, &ledger, mcphost::state::now_unix());
                        if !breaking.is_empty() {
                            eprintln!(
                                "contract dump --check: {} would be a breaking change unless contracts/deprecations.json announces it:",
                                path.display()
                            );
                            for v in &breaking {
                                eprintln!("  - {}", v.message());
                            }
                            std::process::exit(1);
                        }
                    }
                    if existing == bytes {
                        println!(
                            "contract dump --check: {} is up to date (contract_version {} contract_sha {})",
                            path.display(),
                            mcphost::api_contract::contract_version_string(&kinds),
                            mcphost::api_contract::contract_sha(&kinds)
                        );
                        Ok(())
                    } else {
                        eprintln!(
                            "contract dump --check: {} is stale (run `mcphost contract dump`): \
                             on disk sha {}, built sha {}",
                            path.display(),
                            mcphost::api_contract::sha_hex(&existing),
                            mcphost::api_contract::contract_sha(&kinds)
                        );
                        if let Ok(committed) = serde_json::from_slice::<serde_json::Value>(&existing) {
                            for member in mcphost::api_contract::missing_envelope_fields(&committed) {
                                eprintln!("  - output_envelope_fields is missing `{member}`");
                            }
                            for path in mcphost::resources::contract_drift(&committed, mcphost::resources::RESOURCE_TEMPLATES) {
                                eprintln!("  - {path} differs from RESOURCE_TEMPLATES");
                            }
                        }
                        std::process::exit(1);
                    }
                } else {
                    // An unparsable committed contract would make every
                    // tool's `since` read as "new" (empty map): refuse and
                    // write nothing.
                    if let Err(msg) = mcphost::api_contract::dump_guard(&path) {
                        eprintln!("{msg}");
                        std::process::exit(2);
                    }
                    std::fs::write(&path, &bytes)?;
                    println!(
                        "contract dump: wrote {} (contract_version {})",
                        path.display(),
                        mcphost::api_contract::contract_version_string(&kinds)
                    );
                    Ok(())
                }
            }
        },
        Command::DocsExamples { action } => match action {
            DocsExamplesCommand::Classify { path } => {
                let path = path.unwrap_or_else(|| PathBuf::from("www/llms-full.txt"));
                let text = match std::fs::read_to_string(&path) {
                    Ok(t) => t,
                    Err(e) => {
                        eprintln!("docs-examples classify: read {}: {e}", path.display());
                        std::process::exit(2);
                    }
                };
                let report = mcphost::docs_examples::classify_text(&path.display().to_string(), &text);
                for line in &report.lines {
                    println!("{line}");
                }
                eprintln!(
                    "fences={} runnable={} fragment={} prose={}",
                    report.total(),
                    report.runnable,
                    report.fragment,
                    report.prose
                );
                Ok(())
            }
            DocsExamplesCommand::Run { url, json, corpus, root, artifact_dir } => {
                let root = root.unwrap_or_else(|| PathBuf::from("."));
                let corpus = corpus.unwrap_or_else(|| root.join(mcphost::docs_examples::CORPUS_PATH));
                let entries = match mcphost::docs_examples::load_corpus(&corpus) {
                    Ok(e) => e,
                    Err(e) => {
                        eprintln!("docs-examples run: {e}");
                        std::process::exit(2);
                    }
                };
                let opts = mcphost::docs_examples::RunOpts {
                    url,
                    tenant_key: std::env::var("MCPHOST_TENANT_KEY").ok().filter(|k| !k.is_empty()),
                    retry_delay: std::time::Duration::from_millis(500),
                };
                let report = match mcphost::docs_examples::run(&opts, &entries).await {
                    Ok(r) => r,
                    Err(e) => {
                        eprintln!("docs-examples run: {e}");
                        std::process::exit(2);
                    }
                };
                let dir = artifact_dir.unwrap_or_else(|| PathBuf::from("target/docs-examples"));
                let artifact = mcphost::docs_examples::write_artifact(&dir, &report)?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&report)?);
                } else {
                    for line in report.render_lines() {
                        println!("{line}");
                    }
                }
                eprintln!("docs-examples run: wrote {}", artifact.display());
                if report.examples_failed > 0 {
                    std::process::exit(1);
                }
                Ok(())
            }
            DocsExamplesCommand::Annotate { path, artifact, root, corpus } => {
                let root = root.unwrap_or_else(|| PathBuf::from("."));
                let corpus = corpus.unwrap_or_else(|| root.join(mcphost::docs_examples::CORPUS_PATH));
                let entries = mcphost::docs_examples::load_corpus(&corpus).unwrap_or_default();
                let report: mcphost::docs_examples::Report = match std::fs::read_to_string(&artifact)
                    .map_err(|e| e.to_string())
                    .and_then(|t| serde_json::from_str(&t).map_err(|e| e.to_string()))
                {
                    Ok(r) => r,
                    Err(e) => {
                        eprintln!("docs-examples annotate: artifact {}: {e}", artifact.display());
                        std::process::exit(2);
                    }
                };
                let text = std::fs::read_to_string(root.join(&path))?;
                print!(
                    "{}",
                    mcphost::docs_examples::annotate(&path.display().to_string(), &text, &entries, &report)
                );
                Ok(())
            }
            DocsExamplesCommand::Extract { check, root, corpus } => {
                let root = root.unwrap_or_else(|| PathBuf::from("."));
                let corpus = corpus.unwrap_or_else(|| root.join(mcphost::docs_examples::CORPUS_PATH));
                let fresh = match mcphost::docs_examples::extract(&root) {
                    Ok(e) => e,
                    Err(errors) => {
                        for e in errors {
                            eprintln!("docs-examples extract: {e}");
                        }
                        std::process::exit(1);
                    }
                };
                if check {
                    let committed = match mcphost::docs_examples::load_corpus(&corpus) {
                        Ok(c) => c,
                        Err(e) => {
                            eprintln!("docs-examples extract --check: {} is stale: {e}", corpus.display());
                            std::process::exit(1);
                        }
                    };
                    let drift = mcphost::docs_examples::corpus_drift(&committed, &fresh);
                    let on_disk = std::fs::read_to_string(&corpus).unwrap_or_default();
                    if !drift.is_empty() || on_disk != mcphost::docs_examples::render_corpus(&fresh) {
                        eprintln!(
                            "docs-examples extract --check: {} is stale (run `mcphost docs-examples extract`); drifted: {}",
                            corpus.display(),
                            if drift.is_empty() { "formatting".to_string() } else { drift.join(", ") }
                        );
                        std::process::exit(1);
                    }
                    Ok(())
                } else {
                    std::fs::write(&corpus, mcphost::docs_examples::render_corpus(&fresh))?;
                    println!("docs-examples extract: wrote {} ({} examples)", corpus.display(), fresh.len());
                    Ok(())
                }
            }
        },
        Command::OauthProbe { url, scenario, client, consent_key_env, json, receipt } => {
            // Deliberately no `init_tracing()`: same rationale as
            // `LlmsTxt`/`Contract Dump` above -- `--json` output must be
            // clean stdout with no JSON log line ahead of it.
            let _ = consent_key_env;
            if let Some(name) = &client
                && mcphost::oauthclient::ClientKind::parse(name).is_none()
            {
                eprintln!(
                    "oauth-probe: --client '{name}' is not one of claude|chatgpt|cursor|vscode|claude-code"
                );
                std::process::exit(2);
            }
            let http_client = reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(10))
                .build()?;
            let args = mcphost::cli::oauth_probe::Args { url, scenarios: scenario, json, receipt };
            let exit_code = mcphost::cli::oauth_probe::run(&http_client, &args).await?;
            if exit_code != 0 {
                std::process::exit(exit_code);
            }
            Ok(())
        }
        Command::WifProbe { base_url, resource, issuer, client_id, kid, priv_pem_file, tenant_key } => {
            // Deliberately no `init_tracing()`: same rationale as
            // `LlmsTxt`/`Funnel` above -- this subcommand's contract is one
            // JSON line per scenario on stdout plus an exit code.
            let priv_pem = std::fs::read_to_string(&priv_pem_file)?;
            let cfg = mcphost::oauthclient::WifProbeConfig {
                resource: &resource,
                issuer: &issuer,
                client_id: &client_id,
                kid: &kid,
                priv_pem: &priv_pem,
                tenant_key: &tenant_key,
            };
            let http = reqwest::Client::new();
            let reports = mcphost::oauthclient::run_wif_scenarios(&http, &base_url, &cfg).await;
            let mut all_passed = true;
            for report in &reports {
                all_passed &= report.passed();
                println!("{}", serde_json::to_string(report)?);
            }
            if all_passed {
                Ok(())
            } else {
                std::process::exit(1);
            }
        }
        Command::Serve { registry_url, print_drain_bound } => {
            if print_drain_bound {
                println!("{}", mcphost::drain::bound_s_from_env());
                return Ok(());
            }
            init_tracing();

            // PRD-mcphost-call-limits-honest five-whys: RLIMIT_NPROC (the
            // fork-storm cap, requirement 6) is a kernel-level no-op for
            // root regardless of any prlimit/setrlimit call -- see
            // `sandbox::fork_storm_cap_is_reliable`'s doc comment for the
            // empirical trace. Every supported deployment runs mcphost as
            // an unprivileged systemd **user** unit, so a real uid of 0
            // here is a misconfiguration; fail loudly rather than silently
            // serve fork-storm-uncapped traffic.
            // SAFETY: getuid() takes no arguments and cannot fail.
            let real_uid = unsafe { libc::getuid() };
            mcphost::sandbox::refuse_to_serve_as_root(real_uid);

            let bind: std::net::SocketAddr = env_or("MCPHOST_BIND", "127.0.0.1:8080").parse()?;
            let public_url = env_or("MCPHOST_PUBLIC_URL", &format!("http://{bind}"));
            // PRD-mcphost-reachability-alt-host requirement 1: read once at
            // startup, same convention as `fleet_ips`/`verified_client_ids`
            // below.
            let alt_public_urls = mcphost::reach::alt_public_urls_from_env();
            let admin_key = std::env::var("MCPHOST_ADMIN_KEY").ok();
            let secret_key = env_or("MCPHOST_SECRET_KEY", "mcphost-dev-secret-key-change-me");

            if admin_key.is_none() {
                tracing::warn!("MCPHOST_ADMIN_KEY is unset; admin.* tools are unreachable");
            }

            // AC19 / requirement 15: off by default. `--registry-url` wins
            // over `$MCPHOST_REGISTRY_URL` when both are given.
            let registry_url = registry_url.or_else(|| std::env::var("MCPHOST_REGISTRY_URL").ok());
            let registry =
                registry_url.map(|base_url| mcphost::registry::RegistryConfig { base_url });
            if registry.is_none() {
                tracing::info!(
                    "registry-publish is disabled (no --registry-url / $MCPHOST_REGISTRY_URL)"
                );
            }

            let signup_rate_limit_per_hour = mcphost::state::signup_rate_limit_per_hour_from_env();

            // PRD-grand-loop-billing requirement 1 (AC1): loaded once at
            // startup, writing plans.toml with defaults if this data dir
            // has never seen one.
            let plans_path = mcphost::plans::PlanCatalog::path_from_env(&data_dir());
            let plans = mcphost::plans::PlanCatalog::load_or_init(&plans_path)?;
            let billing_config = mcphost::billing::BillingConfig::from_env();
            if billing_config.secret_key.is_none() {
                tracing::info!(
                    "billing is disabled (no MCPHOST_STRIPE_SECRET_KEY); quotas still enforce"
                );
            }
            let billing_http_client = reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(10))
                .build()?;
            // No key configured: `billing.checkout` always refuses with
            // `billing_unavailable` before this client would ever be
            // called (AC4), but `AppState` still needs a concrete value
            // for the field, so an empty secret key is a harmless stand-in.
            let stripe_secret_key = billing_config.secret_key.clone().unwrap_or_default();
            let billing_client: Arc<dyn mcphost::billing::BillingClient> = Arc::new(
                mcphost::billing::StripeClient::new(billing_http_client, stripe_secret_key),
            );

            // PRD-mcphost-human-claim-magic-link requirement 5 (AC6): same
            // "always build the real client, let the config's own
            // `is_configured()` gate behavior" choice as billing above --
            // an empty `api_url`/`from` stand-in is harmless since
            // `claim::post_claim` never calls `send` when
            // `!email_config.is_configured()`.
            let email_config = mcphost::email::EmailConfig::from_env();
            if !email_config.is_configured() {
                tracing::info!(
                    "claim email delivery is disabled (no MCPHOST_EMAIL_API_URL); claim pages still render"
                );
            }
            let email_http_client = reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(10))
                .build()?;
            let email_client: Arc<dyn mcphost::email::EmailClient> =
                Arc::new(mcphost::email::HttpEmailClient::new(
                    email_http_client,
                    email_config.api_url.clone().unwrap_or_default(),
                    email_config.api_key.clone(),
                    email_config.provider,
                ));
            let draft_config = mcphost::drafter::DrafterConfig::from_env();
            let drafter: Option<Arc<dyn mcphost::drafter::Drafter>> = if draft_config.is_configured() {
                Some(Arc::new(mcphost::drafter::HttpDrafter::new(draft_config)?))
            } else {
                None
            };
            let claim_token_ttl_secs = mcphost::state::claim_token_ttl_secs_from_env();
            let claim_rate_limit_per_hour = mcphost::state::claim_rate_limit_per_hour_from_env();
            // loop/mcphost-fleet-ips: our own fleet boxes (orch, hub) now
            // run synthorg against this host from public IPs -- read once
            // at startup alongside every other MCPHOST_* env var here.
            let fleet_ips = mcphost::state::fleet_ips_from_env();
            // PRD-mcphost-oauth-unverified-client-consent-warning P1:
            // read once at startup, same convention as `fleet_ips` above.
            let verified_client_ids = mcphost::state::verified_client_ids_from_env();

            let db = Db::open(&data_dir())?;
            db.migrate().await?;
            db.set_plan_calls_retention(&plans);
            let authz_key = mcphost::authz::AuthzSigningKey::load_or_generate(&data_dir())?;
            // PRD-mcphost-data-retention requirement 1: (re-)sync
            // `retention_policy` from env on every start, so a changed
            // `$MCPHOST_RETENTION_*_DAYS` takes effect on restart.
            db.seed_retention_policy_from_env().await?;

            // PRD-mcphost-host-tool-deprecation requirement 2: read once at
            // startup, same convention as `plans` above. Repo-relative
            // (like `www/llms.txt`'s default in the `LlmsTxt` subcommand),
            // not `$MCPHOST_DATA_DIR`-relative: this is a static, committed
            // artifact, not per-deployment runtime data. A missing file
            // reads as empty (see that function's own doc); anything else
            // (malformed JSON) fails startup loudly rather than silently
            // serving with an unenforced ledger.
            let deprecations_path = std::path::PathBuf::from(mcphost::api_contract::DEFAULT_DEPRECATIONS_PATH);
            let deprecations = mcphost::api_contract::load_deprecations(&deprecations_path)?;

            // Requirement 3's "the host's own domain" SSRF rule: a
            // published `http` tool may never target this host's own
            // public endpoint.
            let mut kinds = KindRegistry::with_builtin();
            let (http_kind, python_kind) = mcphost::kinds::network_kinds(&public_url, &data_dir())?;
            kinds.register(std::sync::Arc::new(http_kind));
            let sandbox_mechanism = Some(python_kind.mechanism());
            tracing::info!(
                mechanism = sandbox_mechanism,
                "python kind sandbox mechanism"
            );
            // PRD-mcphost-sandbox-ready requirement 1: run the sandbox
            // self-test now, after `detect_mechanism`, and await it to
            // completion before the HTTP listener below ever starts
            // accepting connections -- so `/healthz`'s `sandbox_ready` is
            // never observably wrong (AC2: "checked_at is within 5s of
            // start") and never claims a mechanism it hasn't exercised
            // (goal 1). A failed self-test does not fail startup: `serve`
            // still runs below regardless (requirement 1).
            python_kind.run_startup_selftest().await;
            // PRD-mcphost-sandbox-file-processing-libs R2: build the shared
            // base env of `sandbox-libs.toml` in the background.
            python_kind.ensure_base_env().await;
            kinds.register(std::sync::Arc::new(python_kind));
            // PRD-mcphost-js-kind: the QuickJS source kind, beside python.
            kinds.register(std::sync::Arc::new(mcphost::kinds::js::JsKind::new(&data_dir())));
            // PRD-mcphost-composition requirement 3 / PRD-mcphost-wasm-kind
            // requirement 5: `chain` and `wasm` are host-side only, with no
            // sandbox/isolation concept or OS dependency to probe first --
            // registered unconditionally, unlike `http`/`python` above which
            // need a domain or a sandbox mechanism first.
            mcphost::kinds::register_host_side_kinds(&mut kinds);

            // PRD-mcphost-session-bound-tenant-key requirement 1: the two
            // new memories below must validate the SAME session ids
            // `session_bindings.issue()` mints (see
            // `SessionBindings::new_sharing_secret`'s own doc comment), so
            // this is built first and shared, not three independent
            // `SessionBindings::new()` calls.
            let session_bindings = mcphost::session_bind::SessionBindings::new();
            let implicit_signup_memory =
                mcphost::session_bind::SessionBindings::new_sharing_secret(&session_bindings);
            let tenant_key_arg_memory =
                mcphost::session_bind::SessionBindings::new_sharing_secret(&session_bindings);
            let contract = Arc::new(mcphost::api_contract::ContractSnapshot::builtin());
            let state = Arc::new(AppState {
                db,
                kinds,
                contract,
                connect_providers: mcphost::connect::ConnectProviders::from_env(),
                secrets: SecretBox::from_passphrase(&secret_key),
                admin_key,
                public_url,
                alt_public_urls,
                call_timeout: mcphost::state::CALL_TIMEOUT,
                registry,
                http_client: reqwest::Client::builder()
                    .timeout(std::time::Duration::from_secs(10))
                    .build()?,
                sandbox_mechanism,
                wasm_runtime_version: Some(mcphost::kinds::wasm::WASM_RUNTIME_VERSION),
                tool_run_limiter: mcphost::state::ToolRunLimiter::new(),
                signup_rate_limit_per_hour,
                plans,
                billing_config,
                billing_client,
                checkout_sessions: std::sync::Arc::new(std::sync::Mutex::new(
                    std::collections::HashMap::new(),
                )),
                accepted_usage_cache: std::sync::Arc::new(std::sync::Mutex::new(
                    std::collections::HashMap::new(),
                )),
                runs: mcphost::runs::RunsRegistry::new(),
                scheduler: mcphost::triggers::SchedulerStatus::new(),
                event_counters: mcphost::hooks::EventCounters::new(),
                event_rate_limiter: mcphost::hooks::EventRateLimiter::new(),
                deprecations: Arc::new(deprecations),
                disk_guard: mcphost::retention::DiskGuard::from_env(),
                compat_token: std::env::var("MCPHOST_COMPAT_TOKEN").ok(),
                build: &mcphost::build_info::BUILD,
                signup_pause: mcphost::state::SignupPause::from_env(&data_dir()),
                claim_token_ttl_secs,
                claim_rate_limit_per_hour,
                email_config,
                email_client,
                owner_verify: mcphost::verify::OwnerVerify::from_env(),
                drafter,
                bans: mcphost::bans::BanCache::new(),
                ban_denials_threshold: mcphost::bans::ban_denials_threshold_from_env(),
                ban_claim_rate_threshold: mcphost::bans::ban_claim_rate_threshold_from_env(),
                oauth: mcphost::oauth::JwksCache::new(),
                oauth_allowed_algs: mcphost::oauth::allowed_algs_from_env(),
                oauth_jwks_ttl_secs: mcphost::oauth::jwks_ttl_secs_from_env(),
                authz_key,
                cimd_cache: mcphost::authz::CimdCache::new(),
                alerts: mcphost::alerts::AlertRegistry::new(),
                contention_tracker: mcphost::alerts::ContentionTracker::new(),
                alert_config: mcphost::alerts::AlertConfig::from_env(),
                alert_quota_trips: mcphost::alerts::QuotaTripTracker::new(),
                estimates: mcphost::preflight::EstimateCounter::new(),
                status_probe_override: mcphost::statusfeed::ProbeOverrides::new(),
                fleet_ips,
                end_user_activity: Default::default(),
                oauth_healthz_cache: Default::default(),
                progress_healthz_cache: Default::default(),
                verified_client_ids,
                session_bindings,
                invite_hints: mcphost::invites::InviteHintTracker::new(),
                feedback_calls: Default::default(),
                lineage_cache: mcphost::lineage::new_cache(),
                lineage_trace_pages: mcphost::lineage::new_trace_page_cache(),
                public_url_sync_deadline: mcphost::state::PUBLIC_URL_SYNC_DEADLINE,
                url_rate_limiter: mcphost::hooks::EventRateLimiter::new(),
                implicit_signup_memory,
                tenant_key_arg_memory,
                redeemed_peers: mcphost::peer_recent::PeerRecents::from_env(),
                reuse_session_tenant: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(
                    mcphost::state::reuse_session_tenant_from_env(),
                )),
                signals: mcphost::signals::Signals::from_env(),
                anon_healthz_extra_key: Default::default(),
                blob_clock_offset_secs: Default::default(),
                confirm_clock_offset_secs: Default::default(),
                onboarding_cache: Default::default(),
                resource_subs: Default::default(),
                listen_hub: Default::default(),
            });
            // PRD-mcphost-abuse-guard-ban-list requirement 6: load the ban
            // cache once before this process ever serves a request, so the
            // very first request after a restart already sees every ban
            // that was active before it.
            state.bans.refresh(&state.db).await?;

            // PRD-mcphost-runs-and-jobs P0 requirement 4 / open question:
            // before the executor ever leases a `queued` run, re-queue
            // (once) any run left `running` by a killed prior process, and
            // reap (P1 requirement 10) anything already past its deadline
            // from before this restart -- both idempotent, both safe to run
            // on every `serve` start even when nothing needs fixing.
            let requeued = state.db.requeue_interrupted_runs_once().await?;
            if requeued > 0 {
                tracing::info!(requeued, "runs: re-queued interrupted runs from a prior process");
            }
            let reaped = state.db.reap_expired_runs().await?;
            if reaped > 0 {
                tracing::info!(reaped, "runs: reaped expired runs from before this restart");
            }
            mcphost::runs::spawn_executor((*state).clone());
            // PRD-mcphost-queue-primitive-v2 R4: the queue dispatcher, beside the executor.
            mcphost::queues::spawn_dispatcher((*state).clone());
            // PRD-mcphost-schedules P0 requirement 3: the scheduler tick,
            // started once here alongside the runs executor above.
            mcphost::triggers::spawn_scheduler((*state).clone());
            // PRD-mcphost-call-trace-replay: `MCPHOST_CALL_TRACE=0` switches
            // call tracing off for the whole process.
            mcphost::calltrace::init_from_env();
            // PRD-mcphost-data-retention requirement 2: the nightly prune,
            // started once here alongside the other two background tasks.
            mcphost::retention::spawn_prune_scheduler((*state).clone());
            // PRD-mcphost-feedback-themes-nightly requirement 3: the 03:10 UTC
            // feedback clustering pass.
            mcphost::feedback::spawn_theme_scheduler((*state).clone());
            // PRD-mcphost-agent-channels requirement 8: the channel
            // retention tick, started once here alongside the other
            // background tasks.
            mcphost::channels::spawn_channel_retention((*state).clone());
            // PRD-mcphost-org-cost-attribution R3: the Monday 07:00 UTC org digest.
            mcphost::org_digest::spawn_weekly((*state).clone());
            // PRD-mcphost-task-handoff-tool requirement 5: the deadline sweep,
            // at most one cadence late.
            mcphost::tasks::spawn_sweep((*state).clone());
            // PRD-mcphost-delegation-bound-to-run-or-session requirement 5:
            // the 60 s idle sweep for session-bound delegated keys.
            mcphost::subkeys::spawn_bound_session_sweep((*state).clone());
            // PRD-mcphost-docs-semantic-search P0 requirement 2: the 10 s
            // docs index tick, started once here alongside the other
            // background tasks.
            mcphost::docs_index::spawn_scheduler((*state).clone());
            // PRD-mcphost-end-user-audit-and-revoke requirement 1: the 10 s
            // end-user activity flush, started once here alongside the
            // other background tasks.
            mcphost::enduserctl::spawn_scheduler((*state).clone());
            // PRD-mcphost-python-dependency-policy requirement 6: the daily
            // dependency-advisory re-audit, started once here alongside the
            // other background tasks (`admin.dependency_reaudit` triggers
            // the same cycle on demand).
            mcphost::deps::spawn_reaudit_scheduler((*state).clone());
            // PRD-mcphost-abuse-guard-ban-list requirement 4/5/6: the
            // minute auto-ban/sweep tick and the 30s cache refresh,
            // started once here alongside the other background tasks.
            mcphost::bans::spawn_tick((*state).clone());
            mcphost::bans::spawn_cache_refresh((*state).clone());
            // PRD-mcphost-table-semantic-model requirement 5: the stale
            // table-model recompute tick, started once here alongside the
            // other background tasks.
            mcphost::tables_model::spawn_tick((*state).clone());
            // PRD-mcphost-sqlite-busy-timeout-audit requirement 6: the
            // minute contention-alert tick, started once here alongside
            // the other background tasks.
            mcphost::alerts::spawn_contention_tick((*state).clone());
            // PRD-mcphost-sqlite-busy-timeout-audit requirement 7: the
            // periodic passive WAL checkpoint, started once here alongside
            // the other background tasks.
            mcphost::db::spawn_wal_checkpoint_scheduler((*state).clone());
            // PRD-mcphost-alerting-webhook requirement 2: the pause-file
            // transition watcher, started once here alongside the other
            // background tasks.
            mcphost::alerts::spawn_pause_watch((*state).clone());
            // PRD-mcphost-alerting-webhook requirement 2: the errors.rate
            // minute tick, started once here alongside the other
            // background tasks.
            mcphost::alerts::spawn_error_rate_tick((*state).clone());
            // PRD-mcphost-status-feed requirement 2/1: the minute
            // self-sampler and the daily rollup+prune tick, started once
            // here alongside the other background tasks.
            mcphost::statusfeed::spawn_tick((*state).clone());
            // PRD-mcphost-sandbox-pool-self-restart-v2 R2: the one consumer
            // of the signals breach events.
            mcphost::pool_restart::spawn_subscriber((*state).clone());
            mcphost::statusfeed::spawn_daily_tick((*state).clone());
            mcphost::perf::set_self_url(format!("http://{bind}"));
            for plan in mcphost::perf::PLANS {
                if let Err(e) = mcphost::perf::ensure_tenant(&state, plan).await {
                    tracing::warn!(error = %e, plan, "perf internal tenant not created at boot");
                }
            }
            mcphost::perf::spawn_tick((*state).clone());
            // PRD-mcphost-db-maintenance-window R6: once a day at the quiet hour.
            mcphost::maintenance::spawn_scheduler(state.db.clone());
            // PRD-mcphost-result-handles P0 requirement 4: the 30s handle
            // expiry tick, started once here alongside the other
            // background tasks.
            mcphost::tables::spawn_tick((*state).clone());
            // PRD-mcphost-second-session-nudge requirement 1: the daily
            // return-nudge sweep, started once here alongside the other
            // background tasks.
            mcphost::returns::spawn_sweep_scheduler((*state).clone());

            mcphost::http::serve_configured(bind, state).await
        }
    }
}
