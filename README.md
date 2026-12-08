# opngw CLI

`opngw` is the command line tool of [opngw](https://github.com/benouarets-dev/opngw): sign in
through the browser, choose a tenant, link a directory to an application, deploy it, read its logs
and variables, and push images to the organization's registry. People never type a password, API
key or token; management tokens are only for pipelines.

The tool is released on its own; it talks to any opngw installation over the management API.

## Install

**Install script** (macOS, Linux; checks the SHA-256 of the download):

```sh
curl -fsSL https://opngw.com/cli/install | sh      # the managed service at opngw.com
curl -fsSL https://<your-console>/cli/install | sh # a self-hosted installation
```

Every opngw installation serves the script at `/cli/install` of its console, with that console
filled in: the installer remembers it in `~/.config/opngw/config.json` (only when there is no
configuration yet), so `opngw login` needs no `--server` afterwards. Without an installation at
hand, use the generic copy (then `opngw login --server https://<your-console>`):

```sh
curl -fsSL https://raw.githubusercontent.com/benouarets-dev/opngw-cli/main/install.sh | sh
```

It installs to `/usr/local/bin` when that is writable, else to `~/.local/bin`, and links
`docker-credential-opngw` to `opngw`. `OPNGW_VERSION=0.1.12` installs a given release,
`OPNGW_INSTALL_DIR=…` another directory, `OPNGW_SERVER=https://…` remembers another console.
You can read it first: `curl -fsSL -o install.sh https://<your-console>/cli/install && less install.sh && sh install.sh`.

A Homebrew formula is coming later.

**Cargo** (from source):

```sh
cargo install --locked --git https://github.com/benouarets-dev/opngw-cli
```

**Release archives:** every [release](https://github.com/benouarets-dev/opngw-cli/releases) has
`opngw-<version>-<target>.tar.gz` for `aarch64-apple-darwin`, `x86_64-apple-darwin`,
`aarch64-unknown-linux-musl`, `x86_64-unknown-linux-musl` (static) and a `.zip` for
`x86_64-pc-windows-msvc`, each with a `.sha256` file, plus `checksums.txt`.

### Windows

In PowerShell:

```powershell
$v = "0.1.12"
$dir = "$env:LOCALAPPDATA\Programs\opngw"
Invoke-WebRequest "https://github.com/benouarets-dev/opngw-cli/releases/download/v$v/opngw-$v-x86_64-pc-windows-msvc.zip" -OutFile "$env:TEMP\opngw.zip"
(Get-FileHash "$env:TEMP\opngw.zip" -Algorithm SHA256).Hash   # compare with checksums.txt of the release
Expand-Archive "$env:TEMP\opngw.zip" -DestinationPath $dir -Force
[Environment]::SetEnvironmentVariable("Path", "$([Environment]::GetEnvironmentVariable('Path','User'));$dir", "User")
```

`opngw registry setup` places a copy named `docker-credential-opngw.exe` next to it.

## Quick start

```sh
opngw login          # confirm the code in the browser (managed service at opngw.com;
                     # self-hosted: opngw login --server https://console.example.com)
opngw whoami
opngw switch --tenant acme/staging

cd my-app
opngw link                                          # bind this directory to an application
opngw env ls
printf %s "$VALUE" | opngw env add smtp-password -e production
opngw env pull                                      # variables into .env.local
opngw deploy --prod --wait                          # stores a changed opngw.yaml first
opngw logs --follow --since 1h
opngw deployments show <id>                         # builds, containers and the DNS status of its hosts
opngw deployments dns-sync <id>                     # publish a live deployment's hosts in DNS again
opngw grants ls                                     # management access waiting for approval
opngw grants approve ABCD-EFGH                      # the waiting deployment starts
opngw db changes realtime show -e production        # public key, limits, URL, connections per database
opngw db changes realtime connections               # open WebSocket connections; kick <id> closes one
opngw db changes realtime key rotate                # asks first; open connections close (also: tokens revoke, apply)
opngw db changes realtime tokens create --claims '{"sub":"u1"}' --ttl 300   # prints the token once
opngw db changes listen app --table todos --filter 'owner_id=eq.u1'          # events as JSON lines; Ctrl-C ends

cd my-worker                                        # wrangler.jsonc, no opngw.yaml
opngw translate                                     # field-by-field mapping + the opngw.yaml it deploys with; writes nothing
opngw translate --all                               # monorepo: every directory with a Wrangler file
opngw deploy --prod --wait                          # translates in memory, stops on errors

opngw registry setup registry.example.com           # docker push signs in through the browser
docker push registry.example.com/acme/shop/api:1.4

opngw email domains enable example.com --purpose both --dns auto   # sending + routing, one verification
opngw email domains verify example.com              # also: status
opngw email sending enable mail.example.com --zone example.com   # prints the DNS records
opngw email sending verify mail.example.com
opngw email sending send --from shop@mail.example.com --to you@example.org --subject Hi --text Hi
opngw email sending list                            # also: status, dns, disable, send-raw

opngw org create "Acme GmbH"                        # slug acme-gmbh; --slug, --json
opngw org delete acme                               # lists what is left; type the slug to confirm
opngw org delete acme --cascade                     # removes applications, databases, buckets … too
```

`opngw db changes listen` subscribes to realtime database changes (opngw ADR-0170) like a browser
and prints every event the server checked for the token as one JSON line (notices go to standard
error); it ends with an error when the server closes the connection (an operator's kick, a rotated
key, a slow consumer). Without `--access-token` an operator gets a ten-minute changes token issued
through the API (claims from `--claims`, default `{}`), renewed while it listens; `--anon` sends
none.

`opngw org create` works where the installation lets people create organizations
(`[organizations] self_service`, opngw ADR-0165); you become the owner. Platform administrators
create them in the platform console. `opngw org delete` is for an owner of the organization or a platform administrator. Without
`--cascade` it stops while the organization still has resources; without a terminal it needs
`--yes`. A cascade that stops midway continues when run again.

### As platform admin

```sh
opngw login --platform --server https://platform.example.com   # type the code there, approve in the app
opngw whoami --platform
opngw platform tenant delete acme/staging --at +2d             # or RFC 3339; suspended until then
opngw platform tenant delete acme/staging --at +2d --no-suspend
opngw platform tenant delete acme/staging --cancel
opngw platform tenant delete acme/staging --now                # type the name, approve the number in the app
opngw platform deletions                                       # --json
opngw logout --platform
```

The platform login is kept apart from the tenant login (`platform` in `config.json`) and ends
after an hour without use, eight hours at most; there is no refresh. Approving it at the platform
console's `/device` page needs the opngw app connected to your account. Platform commands never
use `OPNGW_TOKEN`: management tokens have no platform access. `--now` waits while you approve the
number in the app; `--yes` replaces only the question and needs `--confirm-name <tenant name>`.

`opngw --help` and `opngw <command> --help` list every command and option. The guide is
[docs/guides/cli.md](https://github.com/benouarets-dev/opngw/blob/main/docs/guides/cli.md) of
opngw; the background is ADR-0089.

## In pipelines (CI/CD)

Pipelines use a management token (console: Settings › API tokens, with the scopes the job needs);
it wins over a stored login:

```sh
export OPNGW_URL=https://console.example.com
export OPNGW_TOKEN=opngw_pat_…
opngw config apply -f opngw.yaml --deploy
opngw deploy --app shop --prod --wait
opngw audit export -o audit.jsonl
```

A deployment whose `kind: management_access` resource asks for more than was approved (opngw
ADR-0138) prints a link and a code and waits until a person approves it (in the console or with
`opngw grants approve <code>`, which needs a login, not a token); with `--json` it prints the
approvals and exits non-zero instead. Once approved, opngw starts the deployment itself.

## Development

```sh
scripts/check.sh   # fmt, Clippy, tests, ShellCheck of install.sh, cleanup
```

`tests/skills.rs` parses every `opngw …` command shown in the agent skills
([opngw-skills](https://github.com/benouarets-dev/opngw-skills)) against the command tree;
`scripts/check.sh` expects a checkout next to this one (or `OPNGW_SKILLS_DIR`;
`OPNGW_SKIP_SKILLS=1` skips it).

### The opngw-core dependency

Manifest validation (`opngw app validate`, `opngw deploy`) and audit verification come from the
`opngw-core` crate of opngw, a git dependency on a release tag (like opngw-agent). After an opngw
release that changes the manifest, raise the tag in `Cargo.toml` and run `cargo update -p opngw-core`.

To build against an unreleased local checkout of opngw (next to this one), override it for one
command without changing `Cargo.toml` or `Cargo.lock` in the commit:

```sh
cargo --config 'patch."https://github.com/benouarets-dev/opngw".opngw-core.path="../opngw/crates/opngw-core"' test
```

(This rewrites `Cargo.lock` locally; `git checkout Cargo.lock` afterwards.)

### End-to-end tests

opngw's control plane drives the built binary in its tests (`OPNGW_CLI`, see opngw's
`scripts/check.sh`), so a change of the API that breaks this tool fails there.

## Release

1. Raise `version` in `Cargo.toml`, run `scripts/check.sh`, commit.
2. Tag and push: `git tag -a v<version> -m "opngw-cli <version>" && git push origin main v<version>`.

`.github/workflows/release.yml` then builds the five targets, creates the GitHub release with the
archives, `.sha256` files and `checksums.txt`, and writes `Formula/opngw.rb` (from
`packaging/homebrew/opngw.rb`) to [benouarets-dev/homebrew-tap](https://github.com/benouarets-dev/homebrew-tap).
That last step needs the repository secret **`HOMEBREW_TAP_TOKEN`**: a fine-grained token with
*Contents: read and write* on `benouarets-dev/homebrew-tap` only. Prereleases (`v1.2.3-beta.1`)
do not update the formula.

`scripts/publish.sh` is the local fallback (same archives and formula, from this machine).

`install.sh` is vendored by opngw as `crates/opngw-control/assets/cli-install.sh` and served by
every installation at `<console>/cli/install`, which replaces the single line `DEFAULT_SERVER=''`
with the console's shell-quoted origin. After changing `install.sh`, copy it there; opngw's tests
compare both files (with this checkout next to opngw) and fail on drift. The generic copy is
`https://raw.githubusercontent.com/benouarets-dev/opngw-cli/main/install.sh`.

## License

[AGPL-3.0-only](LICENSE).
