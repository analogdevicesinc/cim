# Code in Motion

Code in Motion, also known as `cim`, manages multi-repository SDK workspaces
and makes it possible to bundle everything needed to setup, build and work with
software projects of any size. With the concept of "manifests," it also allows
to create dedicated manifest gits for all sorts of projects and purpose. A
company can for example, put all their manifests at an internal only git, which
allows them to have a single source and entrance point for all their SDKs and
software projects. At the same time, they might have external facing manifests
for customers and partners, which can be public or private.

Setting up and building an entire project takes a handful of commands,
typically around 5 lines in a shell. The tool standardizes build targets across
projects (sdk-xyz commands), so teams don't need to learn different conventions
for each software project. Still, advanced users can continue working with the
underlying build systems directly if needed. The defaults make the common case
easy. `cim` minimizes duplication by letting you share toolchains, workspace
components, and git mirrors across your projects. Because `cim` ships as a
command-line tool, it works with CI/CD systems like GitHub Actions out of the
box. The goal is to deliver production-ready software projects either as
standalone projects or in the form of SDKs, both that avoid the struggle with
tooling.

This `README.md` is the technical documentation for `cim`. For a more high
level overview, the motivations and FAQ, please check the
[https://analogdevicesinc.github.io/cim](https://analogdevicesinc.github.io/cim)
website.

## What problems does this solve?

- **Automated setup**: replace manual README instructions and copy-paste
  command workflows with a single init command
- **Repository synchronization**: clone and update git repos to exact commits
  specified in a manifest
- **Toolchain management**: download and extract cross-platform toolchains with
  OS/architecture filtering
- **Reproducible builds**: makes it possible to lock all dependencies to
  specific versions for consistent environments
- **Offline operation**: mirror repos and artifacts locally, to save bandwidth,
  disc space, and setup time
- **Workspace isolation**: everything lives in the workspace folder except host
  OS dependencies and the shared mirror - no scattered files across your
  system. Deleting the workspace deletes it all.

---

## Table of contents

- [Installation](#installation)
- [Quick Start](#quick-start)
- [Advanced Usage](#advanced-usage)
- [Manifest](#manifest)
- [Examples](#examples)
- [Experimental Features](#experimental-features)

## Installation

### Requirements

**Required:**
- `git` 2.0+
- `make`
- `tar` and `unzip`
- `python3` 3.8+, `venv`, and `pip`
- `curl` or `wget`

On Ubuntu for example, you can install those dependencies with:

```bash
sudo apt install -y git make tar unzip python3 python3-pip \
    python3-venv curl wget
```

**Optional:**
- [Rust 1.56+](https://rust-lang.org/tools/install/) (to build from source)
- Docker (for containerized development)

### Install Script (Linux and macOS)

The quickest way to install the current release:

```bash
curl -fsSL https://analogdevicesinc.github.io/cim/install.sh | sh
```

The script detects your OS and architecture (including musl systems such as
Alpine), downloads the matching release, installs the `cim` binary, and reports
whether `~/.local/bin` is on your `PATH`.

It always installs the current release, and takes no arguments — the
environment variables below are the only way to configure it. To install some
other version, download it from the [releases
page](https://github.com/analogdevicesinc/cim/releases) as described under
[Download precompiled binary](#download-precompiled-binary).

#### Upgrading

Once `cim` is on your `PATH`, upgrade it with the tool itself — no need for the
install script:

```bash
cim utils update
```

It resolves the `cim` on your `PATH`, compares it against the newest GitHub
release, and reports `cim is already up to date` without downloading anything
when there is nothing newer. Otherwise it replaces that binary in place,
keeping the previous one alongside it as `cim.old` so you can roll back a
failed replacement. Self-update is unavailable on Windows, so download a new
release manually there.

If your `cim` lives somewhere you can't write, such as `/usr/local/bin` on a
machine where you aren't root, run the upgrade with `sudo` so the process
replacing the binary has permission to that directory:

```bash
sudo cim utils update
```

Re-running the install script also upgrades an existing install, and
`CIM_FORCE=1` makes it reinstall even when the version already matches — useful
for repairing a damaged binary:

```bash
curl -fsSL https://analogdevicesinc.github.io/cim/install.sh | CIM_FORCE=1 sh
```

#### System-wide install

By default the binary lands in `~/.local/bin` (a per-user location). To install
to a different directory, set `CIM_BIN_DIR`. For a system-wide install into
`/usr/local/bin` — available to every user and usually already on `PATH` — run
the pipe under `sudo` so the shell writing the file has permission to that
directory:

```bash
curl -fsSL https://analogdevicesinc.github.io/cim/install.sh \
  | sudo CIM_BIN_DIR=/usr/local/bin sh
```

Note that `sudo` here elevates `sh` (the process that writes the binary), not
`curl`. Keep `CIM_BIN_DIR=...` after `sudo` so the variable reaches the
elevated shell.

`CIM_BIN_DIR` takes precedence over the `PATH` lookup described earlier: set it
and the script installs exactly there, regardless of where a `cim` may already
exist. If that new copy ends up shadowed by another `cim` earlier in your
`PATH`, the script warns you and names the file that actually runs.

### Download precompiled binary

`cim` ships as a single binary (no installer needed). Download the [newest
release](https://github.com/analogdevicesinc/cim/releases) for your platform
from GitHub and place it in a directory on your PATH.

```bash
tar -xzf cim-*.tar.gz
chmod 711 cim
cp cim $HOME/.local/bin/
# or
cp cim $HOME/bin/
# or
sudo cp cim /usr/local/bin/
# or to a PATH similar in Windows.
```

### Build from source

```bash
git clone https://github.com/analogdevicesinc/cim.git
cd cim
cargo build --release
```

Binary location: `target/release/cim`

#### Install

```bash
cargo install --path dsdk-cli
```

Or copy to a directory in your PATH:

```bash
cp target/release/cim ~/.local/bin/
```

### Shell completion

`cim utils completion <SHELL>` prints a completion script for bash, zsh, or
PowerShell. `cim` generates the script from its own command-line definition, so
it always matches the installed version, including after `cim utils update`.
Run `cim utils completion` to list the supported shells, or `cim utils
completion <SHELL> --help` for the setup steps below.

**bash** - add to `~/.bashrc`:

```bash
eval "$(cim utils completion bash)"
```

macOS ships bash 3.2. Install a newer bash first: `brew install bash`.

**zsh** - add to `~/.zshrc`, after `compinit` has run (most zsh frameworks run
it for you):

```zsh
# Only needed if completion is not enabled yet
autoload -U compinit && compinit

source <(cim utils completion zsh)
```

**PowerShell** - add to `$PROFILE`:

```powershell
cim utils completion powershell | Out-String | Invoke-Expression
```

**Upgrading from `completions/install.sh`** - earlier versions of this
repository included a hand-written bash script that's no longer maintained.
Remove any copy it installed, so it doesn't override the generated script:

```bash
rm -f ~/.local/share/bash-completion/completions/cim
sudo rm -f /usr/share/bash-completion/completions/cim /etc/bash_completion.d/cim
```

and delete the `source .../completions/cim` or `source .../cim.bash` line
it added to `~/.bashrc`.

---

## Quick start

Manifests define SDK targets. They live locally (for example,
`~/devel/cim-manifests`) or come from git repositories.

### List available targets

A public manifest repository lives at
[https://github.com/joabech/cim-manifests](https://github.com/joabech/cim-manifests)
with a mix of open source and Analog Devices-specific targets. This URL may
move to a different location in the future. In the meantime, you are welcome to
contribute to this repository with new targets and improvements to existing
ones.

```bash
cim list-targets
cim list-targets --source https://github.com/<path-to-a>/cim-manifests
cim list-targets -t optee-qemu-v8  # show versions
# diagnose auth issues
cim list-targets --source https://github.com/org/private-manifests --verbose
```

### Manifest source formats

`--source` (and `default_source` / `alternate_sources` in the config file)
accepts any of the following:

| Form | Example | How `cim` reads it |
|------|---------|----------------|
| HTTPS URL | `https://github.com/org/manifests.git` | cloned with git |
| SCP-style SSH | `git@github.com:org/manifests.git`, `user@host:/srv/git/manifests.git`, `myalias:org/manifests` | cloned with git |
| SSH URL | `ssh://git@host/org/manifests.git` | cloned with git |
| `file://` URL | `file:///srv/git/manifests.git` | cloned with git |
| Bare repository path | `/srv/git/manifests.git` | cloned with git |
| Working-tree path | `~/devel/cim-manifests` | cim reads it in place. With `--version`, cim clones it with git into a temporary directory and checks it out at that version (it uses only committed content) |

A source is SCP-style SSH, as in git, when it contains a `:` and no `/` comes
before the first `:`. A string that names an existing local path is always read
locally, and a single drive letter (`C:\`, `C:/`) is never taken as a host. cim
treats a local path as a bare repository when it contains `HEAD` and `objects/`
but no `targets/` directory.

For every git form, `--version` (`-v`) checks out the given branch or tag. cim
records the source and version in the workspace's `.workspace` file, and later
commands that need the original target directory (for example `cim release`
resolving relative `copy_files` sources) clone it again at that version. When
you use a working-tree path without `--version`, cim records it as its
`targets/<name>` directory and reads it in place.

### Authentication for private repositories

`cim` uses the host system's **git** binary for all git operations. For public
repositories, cim needs no credentials. For private repositories — especially
those behind GitHub Enterprise with SAML SSO — git's own credential helpers
handle authentication.

Since `cim` delegates to `git`, any credential method your system git supports
(Git Credential Manager, SSH agent, credential helpers, keychains) works
automatically.

Add `--verbose` to any `cim` command to trace which git commands cim runs.

#### Regular users: `gh` command-line tool (recommended for SAML SSO organizations)

`gh auth login` is the recommended setup for any private GitHub repository, and
the only reliable method for organizations that enforce SAML SSO (such as
enterprise GitHub organizations).

```bash
# Install gh: https://cli.github.com

# Authenticate (choose: GitHub.com → HTTPS → Login with a web browser)
gh auth login

# For a GitHub Enterprise Server host
gh auth login --hostname github.your-company.com
```

On Linux, `gh auth login` adds `gh auth git-credential` as a credential helper
to `~/.gitconfig`. On macOS it stores the OAuth 2.0 token in the system
Keychain instead.

For SAML SSO organizations, after logging in you must also grant your token
access to the org. Visit `https://github.com/settings/tokens`, find your token,
and click **Configure SSO** to grant access.

#### SSH

SSH keys bypass the HTTPS credential system entirely and work with all GitHub
organizations without any SAML SSO setup:

```bash
# Add your public key at https://github.com/settings/keys
# then map HTTPS URLs to SSH in ~/.gitconfig:
[url "git@github.com:org/"]
    insteadOf = https://github.com/org/
```

#### CI: `GITHUB_TOKEN` environment variable

In headless CI environments, set a personal access token with `repo` scope. For
SAML SSO organizations, grant the token access to the org (visit
`https://github.com/settings/tokens`, then select `Configure SSO` and grant
access).

```bash
export GITHUB_TOKEN=ghp_...
cim list-targets --source https://github.com/org/private-manifests
```

On macOS CI runners, or any system whose `/etc/gitconfig` configures a
credential helper that could prompt interactively, add:

```bash
export GIT_CONFIG_NOSYSTEM=1
export GITHUB_TOKEN=ghp_...
```

This bypasses the system-level credential helper and ensures `cim` uses
`GITHUB_TOKEN` without any interactive prompts.

### Initialize a workspace

```bash
cim init -t optee-qemu-v8
```

Creates workspace at `$HOME/dsdk-optee-qemu-v8`. Use `-w` or `--workspace` to
specify a different location.

By default `cim` expects `targets/<target>/sdk.yml`. Projects that use
`targets/` for something else, or have their own layout, can keep manifests
anywhere by adding a `.cim.yml` at the repository root. It replaces the
`targets/` lookup:

```yaml
# directory globs, like Cargo workspace members: every matched subdirectory
# holding an sdk.yml is a target named after the directory
members: ["boards/*", "tools/*"]

# explicit entries (optional, can be combined with members)
targets:
  docs: tools/documentation/sdk.yml
```

```bash
cim list-targets -s https://github.com/org/project.git
cim init -t stm32f4 -s https://github.com/org/project.git
```

`-M`/`--manifest-path` (relative to the repository root) overrides `.cim.yml`.
`--target` then only names the workspace. Without either, `cim` falls back to
`targets/<target>/sdk.yml` (the same as `members: ["targets/*"]`). Duplicate
target names are an error. Versions (`cim list-targets -t NAME`) are still
branches or tags named `<name>-*`, and `cim` looks up an `extends:` base the
same way as any other target.

### Build and test

```bash
cd ~/dsdk-optee-qemu-v8
cim install toolchains   # install toolchains defined in the manifest
cim makefile             # generate Makefile
make sdk-build           # build
make sdk-test            # test
```

### One-shot: pick, init, and build

`cim bootstrap` combines the preceding steps into a single command: pick (or
accept) a target and version, initialize the workspace, and run its build
phases -- all in one go.

```bash
cim bootstrap
```

Without `--target`, it shows an interactive numbered list of every available
target (and, after that, its versions) to choose from. See
[bootstrap](#bootstrap) below for CI-friendly explicit flags, configuring which
phases run, and a caveat about host OS dependencies.

---

## Advanced usage

### Concepts

**Workspace**: a directory with sdk.yml, os-dependencies.yml,
python-dependencies.yml, cloned git repos, and a .workspace marker file.
Workspaces stay isolated.

**Mirror**: local cache at `$HOME/tmp/mirror` by default, for offline
operation. Stores downloaded toolchains, files, and repo mirrors. It's a
machine-local cache, not part of any manifest, and cim resolves it with the
following precedence (highest first): the `--mirror` flag, `mirror` under
`[workspace]` in `~/.config/cim/config.toml`, then the built-in default. You
can opt out of mirroring entirely with `--no-mirror`.

> [!WARNING]
> **Mirror dependency warning**: workspaces initialized from a mirror borrow
> git objects from it via git alternates (`.git/objects/info/alternates`). This
> means the workspace git history depends on the mirror being present. Your
> working tree files and any commits you have made locally are always safe, but
> git operations that traverse history (`git log`, `git checkout <old-sha>`,
> `git diff HEAD~N`) fail if you remove the mirror.
>
> If the mirror is accidentally deleted, re-running `cim update` restores it
> and the workspace recovers automatically — with no data loss.
>
> If you really want to make a workspace fully self-contained and independent
> of the mirror, run the following inside each git repository in the workspace:
>
> ```bash
> git fetch --unshallow
> ```
>
> This copies all borrowed objects from the mirror into the workspace itself.
> From that point the workspace no longer needs the mirror for git operations.

**Target**: predefined SDK configuration in a manifest repository under
`targets/<name>/sdk.yml`.

### Common commands

#### `list-targets`

Show available SDK targets from manifest repo.

```bash
cim list-targets [--source URL|PATH] [--target NAME]
```

#### `init`

Initialize workspace from target.

```bash
cim init --target NAME [--workspace PATH] [--version VERSION]
          [--match REGEX] [--include-group NAMES] [--exclude-group NAMES]
          [--install] [--full] [--symlink] [--no-mirror] [--mirror PATH]
```

- `--install` (`-i`): install toolchains and pip packages after init
- `--full` (`-F`): complete setup including OS dependencies (requires sudo)
- `--symlink` (`-l`): install to mirror with symlinks in workspace
- `--match REGEX` (`-p`): only clone repos matching pattern
- `--include-group NAMES` (`-g`): only clone repos belonging to these comma-separated groups
- `--exclude-group NAMES` (`-G`): skip repos belonging to these comma-separated groups
- `--no-mirror` (`-N`): turn off mirroring for this workspace
- `--mirror PATH` (`-m`): override the mirror cache directory for this invocation (see [Mirror](#concepts))

Every option also has a short form (shown by `-h`), except `--verbose`.

#### `bootstrap`

Pick (or accept) a target and version, initialize a workspace, and run its
build phases -- all in one command. It delegates to the same underlying logic
as `init`, so every flag it accepts behaves identically. It adds target and
version selection before, and phase execution after.

```bash
cim bootstrap [--target NAME] [--source URL|PATH] [--version VERSION]
              [--workspace PATH] [--match REGEX] [--include-group NAMES]
              [--exclude-group NAMES] [--no-mirror] [--mirror PATH]
              [--yes] [--cert-validation MODE]
```

- Omit `--target` to pick interactively from a numbered list of every target
  found across configured manifest sources -- only shown when running in a
  terminal. Without a terminal (for example CI), omitting `--target` is an
  error: pass it explicitly instead.
- Omit `--version` to pick interactively (same terminal-only rule), or fall
  back to the target's default version.
- The `[bootstrap]` table in `config.toml` controls which phases run afterward
  and whether `bootstrap` passes `--force`/`--symlink` to the underlying `init`
  -- see [Configuration File](#configuration-file):

  ```toml
  [bootstrap]
  # Default when this key is omitted entirely: ["envsetup", "build", "test"]
  phases = ["envsetup", "build", "test"]
  force = false
  symlink = false
  jobs = 8
  ```

  Each phase name must be one sdk.yml declares (or one of the standard
  `envsetup`/`build`/`clean`/`test`/`flash`/`help` phases) and runs as `make
  sdk-<phase> -j<jobs>`, in order, stopping at the first failure. Set `phases =
  []` to only create the workspace and run no phases.
- `jobs` controls the `-j<N>` passed to each `make sdk-<phase>` call. When
  omitted, it defaults to the number of logical CPUs on the machine running
  `cim`, queried at runtime (never hardcoded at compile time).

> [!NOTE]
> **`bootstrap` doesn't install OS dependencies**: it always runs what
> `init --install` runs, never `--full`, so host OS packages from
> `os-dependencies.yml` are never installed automatically. If a target
> needs system packages, run `cim install os-deps` (or a one-off `cim init
> --full ...`) manually, once, before using `bootstrap` against that
> target -- otherwise its build phases may fail for missing tools.

#### `update`

Update git repos in workspace. By default, if you created the workspace with
`--match`, cim updates only the matched repositories.

```bash
cim update [--match REGEX] [--include-group NAMES] [--exclude-group NAMES]
           [--all] [--no-mirror] [--mirror PATH]
```

- `--all`: update all repositories, ignoring any stored match filter from init.
  Clears the stored filter so later updates also cover all repositories.
- `--include-group NAMES` / `--exclude-group NAMES`: same group filtering as
  `init` (see [Repository Groups](#repository-groups)).

#### `makefile`

Generate Makefile from sdk.yml (run from workspace). Emits standard `sdk-*`
targets (`sdk-build`, `sdk-test`, `sdk-clean`, `sdk-flash`, `sdk-envsetup`,
`sdk-help`) and a target per git repository. Per-git build fragment files
(`<name>.mk`) are auto-discovered and added as `-include` directives
automatically. cim searches the checkouts of the gits marked `fragments: true`
(see the `gits:` section), the most derived level's first, so with `extends:` a
derived target's `<name>.mk` wins over the base's. With no marked git it
searches the `build_folder` directories (default: `build/`). Both follow the
same rule: the later entry wins. For each repository the last marked git, or
the last `build_folder` entry, that has `<name>.mk` provides it.

The generated Makefile sets `.DEFAULT_GOAL := all` ahead of the `-include`
lines, so a bare `make` always runs `all` (`sdk-build`, plus `sdk-test` when
test work exists) rather than whichever target happens to come first in an
included fragment.

```bash
cim makefile [--no-dividers] [--include-group NAMES] [--exclude-group NAMES]
```

- `--include-group NAMES` / `--exclude-group NAMES`: same group filtering as
  `init` (see [Repository Groups](#repository-groups)). If you pass neither
  flag, cim reuses the group filter stored in the workspace by `cim init`/`cim
  update`, so the generated Makefile's git targets and `install-all` step stay
  consistent with whichever repositories are actually present in the workspace.
  cim prunes `install:` steps whose `depends_on_gits` names a git excluded this
  way from the Makefile — see `depends_on_gits` in the `install:` section
  below. Likewise, cim leaves out `install:` steps whose `os` doesn't match the
  host.

To suppress auto-discovered per-git `build/<name>.mk` fragments for specific
repositories, add an `exclude` list to the `makefile_include` key in `sdk.yml`
for that target:

```yaml
# sdk.yml — suppress build/qemu.mk and build/trusted-services.mk
makefile_include:
  files:
    - include extra.mk   # optional explicit includes
  exclude:
    - qemu
    - trusted-services
```

The `files` key lists explicit `-include` directives to emit verbatim.
`exclude` names the repositories whose auto-discovered fragments cim omits.
Both keys are optional. The legacy bare-list form (`makefile_include: [include
extra.mk]`) remains supported and implies no exclusions.

#### Custom phases

By default, `cim` generates six standard `sdk-*` targets: `sdk-envsetup`,
`sdk-build`, `sdk-test`, `sdk-clean`, `sdk-flash`, and `sdk-help`. Unlike the
others, `sdk-help` is always generated even without any configuration: it
prints the available `sdk-<phase>`/`install-<name>` targets by default. Add a
custom `help:` target (same form as `build:`/`clean:`/etc.) to override that
default body, or a `<repo>-help` target in a `build/<name>.mk` fragment to add
it as a dependency alongside the default listing. You can extend the phase list
further with custom phases by adding a `phases:` key to `sdk.yml`:

```yaml
phases:
  - deploy
  - lint
  - docs
```

This generates `sdk-deploy`, `sdk-lint`, and `sdk-docs` targets alongside the
standard six. You can write a custom phase in two ways and combine them.

**Top-level target in `sdk.yml`.** Define a key named after the phase, in the
same form as `build:`/`clean:`/etc. (a command list, a multi-line string, or an
object with `commands` and `depends_on`):

```yaml
phases:
  - prune

prune:
  commands: |
    cim foreach "echo prune ..."
```

The commands become the recipe of `sdk-prune`. With `extends:`, a derived
target inherits the base's custom phase targets and replaces one by defining a
key of the same name, or extends it with `${{ INHERIT }}` as for the standard
phase targets (see [Following base changes on
purpose](#following-base-changes-on-purpose-pinning-the-base)). cim ignores
keys that aren't a valid target, so make sure the phase appears under `phases:`
and you spell the key the same.

**Per-repository `.mk` fragments.** Add them to your `build_folder` (default:
`build/`). For example, add `build/myrepo.mk` with targets like:

```makefile
myrepo-deploy:
	@echo "Deploying myrepo..."
	# deployment commands here

myrepo-lint:
	@echo "Linting myrepo..."
	# linting commands here
```

The Makefile auto-discovers these as `sdk-deploy` and `sdk-lint` overlay
targets. Custom phases are useful for workflows like deployment, linting,
documentation generation, or other domain-specific build operations.

#### foreach

Run command in each repo.

```bash
cim foreach "COMMAND" [--match REGEX] [--include-group NAMES] \
    [--exclude-group NAMES]
# Example: cim foreach "git status"
```

#### Repository groups

Each entry in `gits:` can declare one or more `group:` names:

```yaml
gits:
  - name: docs-site
    url: https://github.com/example/docs-site.git
    commit: main
    group: docs   # or a list: group: [docs, optional]
```

A repository with no `group:` set implicitly belongs to the `default` group.
`--include-group`/`--exclude-group` (accepted by `init`, `update`, `foreach`,
`makefile`, and `install pip`) take comma-separated group names and filter
which repositories cim clones, updates, targets, includes in the generated
Makefile, or installs per-repo Python deps for:

```bash
cim init -t my-sdk --include-group docs
cim init -t my-sdk --exclude-group docs,optional
```

`--match` (regular expression on repository name) and `--include-group`/
`--exclude-group` work together: a repository must meet both filters to
qualify.

The gits that provide the per-git `<name>.mk` fragments (the gits marked
`fragments: true`, or else the git of every `build_folder` entry, by default
the one named `build`) are always kept, whatever group selection you use.
Without it the workspace would have no `<git>-<phase>` targets. `--match` still
applies to it as it does to any other repository.

If a git excluded by group or pattern filtering (or removed by an overlay's
`gits: remove:`) appears in an `install:` step's `depends_on_gits`, cim drops
that install step from the generated Makefile too — see `depends_on_gits` in
the `install:` section below.

#### `add`

Add git repo to workspace config.

```bash
cim add --name NAME --url URL --commit COMMIT
```

#### `install`

**os-deps** - Install system packages from os-dependencies.yml

```bash
cim install os-deps [--yes] [--no-sudo] [--yes]
```

**pip** - Install Python packages

```bash
cim install pip [--profile PROFILE] [--symlink] [--force]
                [--include-group NAMES] [--exclude-group NAMES]
# Example: cim install pip --profile dev,docs
```

This installs from two sources:

- **Per-git deps** declared via `python-deps:` on `gits:` entries in `sdk.yml`,
  each installed into an isolated venv at `.cim/<git>/.venv`.
  `--include-group`/ `--exclude-group` filter which repositories' deps cim
  installs here (see [Repository Groups](#repository-groups)). If you pass
  neither, cim reuses the group filter stored in the workspace by `cim
  init`/`cim update`, so this never reaches into a checkout that you
  deliberately excluded and doesn't exist.
- **Shared workspace deps** from `python-dependencies.yml` profiles, installed
  into `<workspace>/.venv` (selected with `--profile`). Group filtering doesn't
  apply here — these are workspace-wide, not per-repo.

If [`uv`](https://docs.astral.sh/uv/) is on `PATH`, cim uses it as a faster
backend. Otherwise cim falls back to `python3 -m venv` and `pip`. The resulting
environments are standard venvs either way.

When using the `uv` backend, cim always passes `--refresh` to `uv pip install`,
telling uv to ignore its cached package metadata and re-verify against the
package index rather than trusting the cache. This works around a `uv` caching
quirk: uv tracks "is this package already satisfied" by the underlying
interpreter's identity rather than by the specific venv directory, so two venvs
seeded from the same system Python — the common case for cim's mirror +
`--symlink` setup — can make uv report a package as already installed in a venv
where cim never installed it. `--refresh` avoids that at the cost of a bit of
extra network/index-lookup time on every `cim install pip`.

With `--symlink`, the workspace venv lives in the shared mirror
(`<mirror>/.venv`) and cim symlinks it into every workspace that uses it. If
that shared venv breaks (for example, its interpreter path became stale after a
system Python upgrade), don't `--force` it from one workspace — that only
reinstalls that workspace's own packages and silently drops whatever any other
workspace sharing the mirror needed. Use `--repair` instead:

```bash
cim install pip --repair
```

`--repair` only ever targets the shared mirror venv (`<mirror>/.venv`), not
per-git venvs, and always operates against whichever mirror the current
workspace resolves to. It proceeds in up to three steps, stopping once one
succeeds:

1. **Health check.** The venv passes the health check if its directory and
   interpreter file (`bin/python3`, or `Scripts\python.exe` on Windows) exist
   *and* that interpreter actually runs (`python3 -c "import sys"` exits
   successfully). If so, `--repair` reports it as already healthy and exits
   without changing anything:

   ```text
   ✓ Shared virtual environment at /home/user/tmp/mirror/.venv already healthy.
   ```

2. **Non-destructive in-place repair.** If the health check fails, cim assumes
   the most common cause: the venv's interpreter is a symlink into whatever
   Python installation created it, and that installation was later upgraded,
   moved, or removed, leaving a dangling symlink even though `pyvenv.cfg` and
   `site-packages` are otherwise intact. cim re-resolves the current system
   Python, repoints the venv's interpreter symlink at it, rewrites the `home =
   ` line in `pyvenv.cfg` to match, and re-runs `python -m ensurepip --upgrade`
   to restore `pip` itself. cim doesn't change any third-party package already
   installed in the venv. If the venv passes the health check afterward,
   `--repair` reports success and stops here.
3. **Full rebuild (last resort).** If in-place repair doesn't fix it, cim
   deletes the shared venv and recreates it from scratch, reinstalling only the
   invoking workspace's own `python-dependencies.yml` profiles. Any other
   workspace sharing the same mirror keeps working off the old (now-gone) venv
   path until it also runs its own `cim install pip`.

You can't combine `--repair` with
`--force`/`--profile`/`--symlink`/`--list-profiles`/`--include-group`/
`--exclude-group`.

**toolchains** - Download and extract toolchains from sdk.yml

```bash
cim install toolchains [--symlink] [--force]
```

**tools** - Install SDK components via install section

```bash
cim install tools [NAME] [--all] [--list]
```

#### `docs`

**create** - Collect documentation from repos

```bash
cim docs create [--force] [--theme THEME] [--symlink]
```

**build** - Build documentation

```bash
cim docs build [--format html|pdf|epub]
```

**serve** - Serve docs locally

```bash
cim docs serve [--port PORT]
```

#### `release`

Create release tags.

```bash
cim release --tag TAG [--include PATTERNS] [--exclude PATTERNS] [--dry-run]
```

`--genconfig` also writes a release `sdk.yml` with every repository's commit
frozen. `--flatten DIR` instead writes the release as a standalone target: cim
merges the target's `extends:` chain (see [Flattening a
target](#flattening-a-target)) and freezes every repository in the workspace
(inherited ones too). The output refers to no base targets. Use it for a
release whose receiver must not see the base manifests:

```bash
cim release --tag v1.0.0 --flatten ../customer-manifests/targets/my-sdk \
    --deny ~/release-deny.txt
```

cim doesn't ship the per-git build fragments (the gits marked `fragments:
true`, or the `build_folder:` folders) as the repositories that hold them:
those hold the fragments of every repository of every level, also ones the
release no longer has and ones a derived target's fragment replaced. The
release has only the fragments in use (the one that wins for each repository,
plus a shadowed one it `include`s), at the same paths and as `copy_files:`
entries, and cim leaves the fragment repositories out of `gits:`. With marked
gits, the release's `build_folder:` lists the folders that hold them, the
winning one last. It fails if a fragment includes another file from a fragment
repository, since the release would not have it, and if a fragment in use is
outside the workspace (an absolute `build_folder:` entry), since the release
can't ship it at the same path.

cim reads the chain from the manifest source recorded in the workspace, or from
`--source`. cim lists every place in the output that still mentions a name
removed by an overlay, so you can review them. The list has one line per file,
with the manifests and build files that can break the release first, then
scripts, then docs and patches. A name that's part of a longer one (`foo` in
`foo-bar` or `foo.zip`) isn't a mention. Short, generic names still give false
hits, so this list isn't an error. `--deny` takes a file with one regular
expression per line (`#` starts a comment). If any output file or line matches
one, the release fails and writes nothing. `DIR` must be new or empty.

The list covers only names the overlays removed. A variable, URL, or path from
a base that the derived target keeps ships unchanged, and nothing marks it as
coming from a base. For those, `--deny` is the only guard, so put in it
everything that must not reach the receiver, such as the host names and
repository paths of the base targets.

#### `config`

Manage user configuration.

```bash
cim config [--list] [--get KEY] [--create] [--edit] [--validate]
```

Config location: `~/.config/cim/config.toml` (Unix/Linux/macOS) or
`%LOCALAPPDATA%\cim\config.toml` (Windows)

#### utils

Utility commands for manifest maintenance.

**hash-copy-files** - Compute and update SHA256 hashes for `copy_files` entries
in sdk.yml

```bash
cim utils hash-copy-files [--dry-run] [--verbose] [--add-missing]
```

**hash-toolchains** - Compute and update SHA256 hashes for toolchain archives
already present in the local mirror

```bash
cim utils hash-toolchains [--dry-run] [--verbose] [--add-missing]
```

**sync-copy-files** - Re-run `copy_files` to sync files to workspace

```bash
cim utils sync-copy-files [--dry-run] [--verbose] [--force]
```

**update** - Self-update cim binary

```bash
cim utils update
```

**completion** - Print a shell completion script (see
[Shell Completion](#shell-completion))

```bash
cim utils completion [bash|zsh|powershell]
```

### Configuration file

`cim config -c` creates it for you. Every setting lives under one of five
tables -- `[workspace]`, `[sources]`, `[build]`, `[network]`, `[bootstrap]` --
for a complete list, generate the file, and check the comments.

```toml
[workspace]
# Override mirror location
mirror = "/custom/mirror"

# Workspace naming prefix (default: "dsdk-")
workspace_prefix = "sdk-"

[sources]
# Override default manifest source
default_source = "https://github.com/<a-path-to>/cim-manifests"

# Additional manifest sources (searched after default_source)
[[sources.alternate_sources]]
url = "https://github.com/myteam/custom-manifests"

[[sources.alternate_sources]]
url = "$HOME/devel/local-manifests"

[build]
# Additional documentation directories
documentation_dirs = "wiki, manual, reference"

[network]
# Certificate validation: "strict" (default), "relaxed" (insecure), "auto"
cert_validation = "strict"

# Hard timeout (seconds) for every git subprocess call (default: 1800)
git_timeout_secs = 1800

# Git low-speed abort: disabled unless both are set (see "Git Command
# Timeout" below)
low_speed_limit = 1000
low_speed_time_secs = 30

[bootstrap]
# Phases 'cim bootstrap' runs after creating the workspace, in order.
# Default when omitted entirely: ["envsetup", "build", "test"]. Set to []
# to only create the workspace and run no phases.
phases = ["envsetup", "build", "test"]

# Whether 'cim bootstrap' passes --force/--symlink to the underlying init
force = false
symlink = false

# Parallel jobs passed as -j<N> to each 'make sdk-<phase>' call.
# Default when omitted: the number of logical CPUs on this machine.
jobs = 8
```

> [!NOTE]
> Note: in TOML, a bare `key = value` line always belongs to whichever table
> header precedes it in the file -- there's no syntax to "return to root."
> Always add new settings directly under the correct `[table]` header, and
> never after some unrelated table or array entry.

### Certificate validation

By default, cim validates TLS certificates when downloading files using strict
checking. If certificate errors appear, you can use the less secure "relaxed"
mode as a workaround.

```bash
# Per-command override
cim install toolchains --cert-validation=relaxed  # INSECURE

# Or set in config.toml
[network]
cert_validation = "auto"  # try strict, fallback to relaxed with warning
```

Use `relaxed` mode only in trusted networks. It disables certificate validation
and is vulnerable to MITM attacks.

### git command timeout

cim guards every git subprocess it runs (clone, fetch, checkout, ls-remote, and
others) with a hard timeout, defaulting to 1800 seconds (30 minutes), as a
backstop for hangs (non-HTTP transports, a stall before any bytes flow,
credential-helper issues).

For large repositories (for example, full kernel or monorepo histories) on
slower links, a full `fetch --all --tags` can legitimately take longer than the
default even with no stalls. Raise the hard timeout in `config.toml`:

```toml
[network]
git_timeout_secs = 3600  # 60 minutes
```

git also has its own HTTP low-speed cutoff (`http.lowSpeedLimit`/
`http.lowSpeedTime`), which fails a transfer that drops below a configured
average speed for too long. cim leaves this **off by default**: large clones
can legitimately dip below typical low-speed thresholds for a while (for
example, while git computes deltas for a large history) without stalling at
all, which caused spurious stops on otherwise-healthy clones of large
repositories. Opt back in by setting both values in `config.toml`:

```toml
[network]
low_speed_limit = 1000      # Abort if slower than 1000 bytes/sec...
low_speed_time_secs = 30    # ...for more than 30 seconds
```

---

## Manifest

The `sdk.yml` manifest defines repositories, build targets, toolchains, and
variables for an SDK target. The `os-dependencies.yml` defines the host OS
packages and the python-dependencies.yml defines the Python packages needed (if
any).

### Example

Note that this example isn't a complete manifest, but rather a demonstration of
the different sections and features. See the [Quick Start](#quick-start)
section for a public facing manifest repository with a range of targets.

#### `sdk.yml`
```yaml
################################################################################
# Manifest variables — optional key-value pairs that can be reused across
# the manifest with ${{ VAR }} syntax.
#
# Values may reference host environment variables using the standard $VAR
# syntax; these are resolved when cim loads the manifest.
#
# Affected fields: git URLs, toolchain name/url/destination, and
# copy_files source/destination.
#
# Variables are also emitted in the generated Makefile as "VAR ?= value"
# (weak assignments), so host environment variables or command-line
# overrides ("make VAR=other") always take precedence.
#
# In build/test/clean and per-repo build commands, ${{ VAR }} is rewritten
# to $(VAR), so Make expands the variable at recipe time rather than at
# manifest load time.
#
# Values may also contain Make references such as $(CUSTOMER) or Make
# function calls; they are passed through verbatim and expanded by Make.
#
# cim prints a warning when a value still contains a reference it cannot
# hand over to Make: an unset host env var ($VAR / ${VAR}), an
# unterminated or empty ${{ }}, an unbalanced $( or a stray $.
################################################################################
variables:
  SDK_BASE_URL: https://artifacts.example.com/sdk  # literal base URL
  SDK_ARCH: $HOST_ARCH                             # resolved from host env var
  RELEASE_DIR: ${{ WORKSPACE }}/release/$(CUSTOMER) # Make ref, expanded by make


################################################################################
# Explicit Makefile includes — appended before auto-discovered fragments.
# Supports ${{ WORKSPACE }} variable references and plain relative paths.
################################################################################
makefile_include:
  - include ${{ WORKSPACE }}/shared/common.mk


################################################################################
# Optional: directory where per-git build fragment files (<name>.mk) are
# auto-discovered by "cim makefile" and added as -include directives.
# Defaults to build/ when absent.
#
# Accepted forms:
#   build_folder: build                   # workspace-relative (default)
#   build_folder: ${{ WORKSPACE }}/build  # same, portable Make variable
#   build_folder: /opt/sdk/fragments      # absolute path
#   build_folder: [build, build-own]      # the later entry wins: for each
#                                         # git, the last folder with
#                                         # <git>.mk provides it
################################################################################
build_folder: build


################################################################################
# Toolchains used in the workspace. Initiated by the "install toolchains"
# command. Uses "os" and "arch" to find the correct toolchain for the host
# system.
#
# post_install_commands: optional commands to run after toolchain installation
# environment: optional vars to set during post-install commands
#   - Supports vars: $PWD (install dir), $WORKSPACE (root), $HOME
#   - Useful for isolating toolchains from system-wide installations
# headers/basic_auth: optional, for downloads that require authentication
#   - headers is a map of header name to value ($VAR/${VAR} expansion in
#     values); same as copy_files:'s headers/basic_auth (see below)
################################################################################
toolchains:
  # Example: ARM GNU Toolchain for aarch32 (macOS ARM64)
  - name: arm-gnu-toolchain-14.3.rel1-darwin-arm64-arm-none-eabi.tar.xz
    url: https://developer.arm.com/-/media/Files/downloads/gnu/14.3.rel1/binrel/
    sha256: e4cea5bb6... # optional, verified on download
    destination: toolchains/aarch32
    strip_components: 1
    os: darwin
    arch: arm64

  # Example: proprietary toolchain behind a Bearer-token-gated download.
  # $API_TOKEN must be exported in the host environment before running
  # "cim install toolchains" -- cim never stores or logs the token.
  - name: toolchain_files.tgz
    url: https://my-remote-server.com/protected/versions/some-toolchain
    destination: toolchains/some-toolchain
    strip_components: 2 # flatten the tarball's embedded version/component dirs
    os: linux
    headers:
      Authorization: "Bearer $API_TOKEN"
    post_install_commands:
      - "find ${{ PWD }} -name '*.so' -exec patchelf --clear-execstack {} \\;"

  # Example: Rust toolchain with environment isolation
  # Downloads rustup installer script and runs it with isolated environment
  # The environment variables ensure Rust installs only in the workspace
  - name:  # Empty name - will be derived from URL as "sh.rustup.rs"
    url: https://sh.rustup.rs
    destination: toolchains/rust
    environment:
      # $PWD expands to the toolchain installation directory (toolchains/rust)
      CARGO_HOME: "$PWD/cargo"
      RUSTUP_HOME: "$PWD/rustup"
      # Prepend cargo bin to PATH (uses existing $PATH from environment)
      PATH: "$PWD/cargo/bin:$PATH"
    post_install_commands:
      - "mkdir -p cargo rustup"
      - "bash ./sh.rustup.rs -y --no-modify-path"
      - "rustup toolchain install nightly-2025-01-01"
      - "rustup default nightly-2025-01-01"
      - "echo 'Rust installation complete in $PWD'"


################################################################################
# Build related commands, these will end up in the Makefile generated by "cim
# makefile". Although there is no limit on the amount of commands here, it's
# recommended to keep it minimal and simple, and put more complex logic in a
# dedicated "build.git" or similar. This is mostly meant to initiate and
# redirect build commands to the different build systems used in the workspace.
#
# Each section (envsetup, build, test, clean, flash, help) supports two formats:
#
# Object format with optional depends_on:
#   build:
#     commands:
#       - $(MAKE) -C build all $(MAKEFLAGS)
#     depends_on:
#       - sdk-envsetup   # run sdk-envsetup before sdk-build in the Makefile
#
# Legacy list format (still works, but no recommended, use the above)
#   build:
#     - $(MAKE) -C build all $(MAKEFLAGS)
#
# depends_on accepts sdk-* target names (sdk-envsetup, sdk-build, sdk-test,
# sdk-clean, sdk-flash, sdk-help) or git repository target names. This is a
# Makefile build-time dependency only — it does not affect git clone ordering.
# Clone ordering is controlled by git_depends_on in the gits section.
#
# Note that there is no requirement on using continue to "make" and tradtional
# Makefiles from here. You can use any build system you want, as long as you
# redirect to it from the high level makefile targets defined here.
################################################################################
# Environment setup commands, these will typically run before the build and
# test commands.
# ${{ VAR }} references in commands become $(VAR) in the generated Makefile,
# so Make expands them at recipe time and they remain overridable.
envsetup:
  - ln -sf qemu_v8.mk build/Makefile
  - echo "Building for arch: ${{ SDK_ARCH }}"

# Build commands — object format showing dependency on sdk-envsetup
build:
  commands:
    - $(MAKE) -C build all $(MAKEFLAGS)
  depends_on:
    - sdk-envsetup
    - platform      # This indicates that the build target for "platform" will
                    # run before the "sdk-build" will run in the generated
                    # Makefile

# Test commands
test:
  - $(MAKE) -C build check $(MAKEFLAGS)

# Clean commands
clean:
  - $(MAKE) -C build clean $(MAKEFLAGS)

# Flash/deploy commands
flash:
  - @echo "This is a QEMU setup, no flashing needed"


################################################################################
# Copy files section - download files to be used during installation
# Support for local files and remote URLs. Support wildcards and directories
# for local sources.
#
# cache: true - will store in mirrors
# symlink: true - will create symlink in workspace instead of copying
# sha256: optional checksum for integrity verification. If the checksum does not
#         match, the file will be re-downloaded (threshold of 3 attempts before
#         an error is reporterd)
# headers: map of header name to value, for URL downloads that need a
#          custom request header (e.g. an auth token). Values may
#          reference a host env var via $VAR/${VAR}; if that var is still
#          unset after expansion, cim fails fast with an error naming it,
#          before making any request. Header names are case-insensitive:
#          defining the same name twice (e.g. Authorization/authorization)
#          is a fail-fast error.
# basic_auth: "user:password" string, curl -u style, for URL downloads that
#          need HTTP Basic auth. Same $VAR expansion and fail-fast behavior
#          as headers.
# os: optional host OS filter (darwin, linux or windows), same values as
#          toolchains:. The entry is only processed on a matching host; omit
#          it to process the entry on every host. Note that "cim utils
#          hash-copy-files" still hashes every entry regardless of os.
################################################################################
copy_files:
  - source: extra.mk
    dest: extra.mk

  - source: https://my-remote-server.com/foobar.zip
    dest: downloads/foobar.zip
    cache: true
    symlink: true
    sha256: 65d1191f755c92d6b7792b1d054cbd3aa6762bb2b0788dedbcaa929497927c98

  - source: https://my-remote-server.com/protected/foobar.tgz
    dest: downloads/protected-foobar.tgz
    headers:
      Authorization: "Bearer $API_TOKEN"
    cache: true

  - source: https://my-remote-server.com/generic/foobar.zip
    dest: downloads/generic-foobar.zip
    basic_auth: "token:$API_TOKEN"
    cache: true

  # Only downloaded on macOS hosts
  - source: https://my-remote-server.com/macos/foobar.zip
    dest: downloads/macos-foobar.zip
    cache: true
    os: darwin


################################################################################
# Triggered by the "install tools" command. Can be used to setup and install
# arbitrary tools, files and binaries.
#
# sentinel: is an optional boolean. If true, a sentinel file
#           (.cim/<name>-installed) is created after successful installation;
#           if that file exists, the step is skipped on subsequent runs. The
#           path is always derived from the step's name -- it cannot be
#           customized. Omit or set to false to disable sentinel tracking.
#           For backward compatibility, an arbitrary string (the old way of
#           specifying a custom sentinel path) is still accepted and treated
#           as true, except for the literal string "false".
# depends_on: other install target names that must run first.
# depends_on_gits: git name(s) (from the gits: section below) this step
#           needs cloned. If any named git is missing from the final,
#           effective gits list -- because it was excluded by
#           --include-group/--exclude-group, or removed by an overlay's
#           `gits: remove:` -- this install step is dropped from the
#           generated Makefile's install-all target. Any other install step
#           that depends_on a dropped step is dropped too (cascading).
#           Omit this field for steps with no git linkage (e.g. downloading
#           a standalone tool); such steps always run and are unaffected by
#           group/overlay git filtering -- the only way to remove them is an
#           overlay's `install: remove:`.
# os: optional host OS filter (darwin, linux or windows), same values as
#           toolchains:. On any other host the step is left out of the
#           generated Makefile (and "cim install tools --list"), and so is
#           any step that depends_on it. Omit it to install on every host.
################################################################################
install:
  - name: protoc
    commands: |
      @mkdir -p opt/protoc bin
      @cd opt/protoc && unzip -q -o ../../downloads/protoc-21.7-linux-x86_64.zip
      @ln -sf ../opt/protoc/bin/protoc bin/protoc
    sentinel: true
    os: linux

  - name: zephyr-python-deps
    depends_on_gits:
      - zephyr
    commands:
      - .venv/bin/pip install -r zephyr/scripts/requirements-base.txt
    sentinel: true


################################################################################
# Git repositories to clone.
#
# name: encourge to use a single name to keep the git in the workspace root, but
# it can be nested if needed.
# build: will generate a Makefile target for this git repository.
# build_depends_on: ensures the listed targets are built before this repository
#             in the generated Makefile (also accepts legacy name "depends_on").
#             Accepts git repository names (e.g. "build") or sdk-* target names
#             (e.g. "sdk-envsetup"). Multiple targets are allowed. This is a
#             Makefile build-time dependency only — clone ordering is controlled
#             separately by git_depends_on.
# git_depends_on: controls clone ordering. Repositories listed here will be
#             cloned before this one. Useful for nested repos where a child
#             path lives inside a parent repo's directory tree. (Unrelated to
#             an install step's depends_on_gits, which links an install: step
#             to the git(s) it needs -- see the install: section above.)
# commit: can be a branch, tag, or specific commit hash.
# fragments: true marks a build git: its checkout holds the per-git <name>.mk
#             fragments that cim makefile auto-discovers. With extends:, every
#             level marks its own build git (give it a name of its own, such
#             as build-priv). They are searched last to first, so the most
#             derived level's <name>.mk wins; one that includes the base's
#             file as well adds to it instead of replacing it. When any git is
#             marked, build_folder: is not used; overlay: modify: sets it.
# python-deps: path(s) to requirements.txt files for this repository's Python
#             dependencies, relative to the git's own checkout directory.
#             Accepts a single path or a list. cim install pip creates an
#             isolated venv for this git at .cim/<name>/.venv and installs the
#             requirements into it. cim makefile then emits a <NAME>_VENV
#             variable (e.g. ZEPHYR_VENV) pointing at that venv, so build
#             fragments can activate it with `. $(ZEPHYR_VENV)/bin/activate`.
#             Use this for per-repo runtime deps; use python-dependencies.yml
#             profiles for workspace-wide cim tooling (docs, lint). See
#             python-dependencies.yml below.
################################################################################
gits:
  - name: build
    url: https://github.com/OP-TEE/build.git
    commit: master
    build:
      - make -C build -j`nproc` $(MAKEFLAGS)

  - name: optee_os
    url: https://github.com/OP-TEE/optee_os.git
    commit: master
    build_depends_on:
      - build

  # Example: a repository with its own Python dependencies. The path is
  # relative to the git's checkout, so this resolves to
  # zephyrproject/zephyr/scripts/requirements.txt. cim installs it into
  # .cim/zephyrproject/zephyr/.venv and exposes it as $(ZEPHYR_VENV).
  - name: zephyrproject/zephyr
    url: https://github.com/zephyrproject-rtos/zephyr.git
    commit: main
    python-deps: scripts/requirements.txt

  - name: optee_client
    url: https://github.com/OP-TEE/optee_client.git
    commit: master
    build_depends_on:
      - optee_os
      - sdk-envsetup  # can also depend on sdk-* target names

  # Example: nested repositories - the parent must be cloned first so that
  # children can be placed inside its directory tree.
  # The URLs here use ${{ SDK_BASE_URL }} defined in the variables section
  # above. The generated Makefile will expose SDK_BASE_URL as a ?= variable,
  # so callers can override it without editing the manifest.
  - name: platform
    url: ${{ SDK_BASE_URL }}/platform.git
    commit: main

  - name: platform/drivers
    url: ${{ SDK_BASE_URL }}/drivers.git
    commit: main
    git_depends_on:
      - platform

  - name: platform/libs
    url: ${{ SDK_BASE_URL }}/libs.git
    commit: main
    git_depends_on:
      - platform
```

#### `os-dependencies.yml`
Define the host OS dependencies here for different OSes. If the distros use the
same package names, you can use YAML anchors to avoid duplication (as seen in
the example below). This file is the source for `cim install os-deps`. `cim`
detects the host OS and distro and then runs the corresponding command with the
corresponding packages. Note that `cim` asks for sudo permissions to install
the packages on Linux systems. The `--no-sudo` flag opts out of sudo, and
`--yes` runs the installation without the interactive confirmation, which can
be useful in CI environments.

`command:` is the command to install packages for that particular OS/distro.
For example, `apt install` for Ubuntu and `dnf install` for Fedora, `brew
install` for macOS, `winget` for Windows etc.

`packages:` is the list of packages to install for that particular OS/distro.
It accepts two forms:

- **Flat list** — the standard form: `packages: *anchor` or an inline sequence.
- **Composed list** — a list of lists, where each element is itself a list
  (typically a YAML anchor). `cim` flattens and deduplicates all sublists into
  one install command at runtime. This is useful when a target needs a shared
  base plus architecture-specific extras, avoiding full list duplication.

```yaml
# Common package lists using YAML anchors for DRY
ubuntu_packages_base: &ubuntu_packages_base
  - build-essential
  - curl
  - git
  - ninja-build
  - python3
  - vim

# x86_64-only packages (no ARM64 equivalents)
ubuntu_packages_x86_64_extras: &ubuntu_packages_x86_64_extras
  - gcc-multilib
  - g++-multilib

fedora_packages: &fedora_packages
  - ccache
  - cmake
  - curl
  - gcc
  - gcc-c++
  - git
  - boost-devel
  - python3
  - vim

# Linux x86_64 (Intel/AMD) dependencies
# Composed form: base list + x86_64-specific extras
linux-x86_64:
  ubuntu-22.04:
    command: "apt-get install"
    packages:
      - *ubuntu_packages_base
      - *ubuntu_packages_x86_64_extras

  fedora-42:
    command: "dnf install"
    packages: *fedora_packages

# Linux ARM64 (Apple Silicon, ARM servers) dependencies
# Flat form: base list only, no multilib packages on ARM64
linux-aarch64:
  ubuntu-22.04:
    command: "apt-get install"
    packages: *ubuntu_packages_base

  fedora-42:
    command: "dnf install"
    packages: *fedora_packages

# Backward compatibility - generic linux (defaults to x86_64 behavior)
linux:
  ubuntu-22.04:
    command: "apt-get install"
    packages:
      - *ubuntu_packages_base
      - *ubuntu_packages_x86_64_extras

  fedora-42:
    command: "dnf install"
    packages: *fedora_packages

macos:
  macos-any:
    command: "brew install"
    packages:
      - autoconf
      - automake
      - ccache
      - cmake
      - gcc
      - git
      - python@3.14
```

#### `python-dependencies.yml`
Define workspace-wide Python dependencies here — typically cim tooling such as
documentation (sphinx) and linting. Everything defined here ends up in the
shared `<workspace>/.venv` folder after you run `cim install pip`. The example
below shows how to define different profiles for different purposes. If you
don't specify a profile when you run the install command, cim uses the
`default` profile. You can also specify more than one profile at once using the
`-p` or `--profile` option.

A profile may list inline `packages:` (optionally version-pinned, for example
`sphinx==7.2.6`) and `requirements:` paths to existing `requirements.txt`
files, so you don't have to copy pins by hand:

```yaml
profiles:
  docs:
    packages:
      - sphinx
    requirements:
      - docs/requirements.txt
```

**Where do Python dependencies go?** Rule of thumb: if a *repository* ships a
`requirements.txt`, declare it via `python-deps:` on that git's `gits:` entry
(it gets its own isolated `.cim/<git>/.venv`). If it's *workspace-wide cim
tooling* shared across repos, put it in a `python-dependencies.yml` profile
(shared `<workspace>/.venv`).

```yaml
profiles:
  # Minimal profile - no additional packages
  minimal:
    packages: []

  # Documentation profile - packages for building and serving docs
  docs:
    packages:
      - sphinx
      - sphinx-rtd-theme
      - myst-parser
      - sphinx-autobuild

  # Development profile - docs + development tools
  dev:
    packages:
      - sphinx
      - sphinx-rtd-theme
      - myst-parser
      - sphinx-autobuild
      - pytest
      - black
      - flake8

  # Full profile - everything
  full:
    packages:
      - sphinx
      - sphinx-rtd-theme
      - myst-parser
      - sphinx-autobuild
      - pytest
      - black
      - flake8
      - mypy
      - pre-commit

# Default profile to use when none specified
default: docs
```

### Composing Manifests: `extends:` and `overlay:`

A target's `sdk.yml` can declare `extends: <base-target>` to build on top of
another target instead of duplicating its whole manifest. This is useful when
targets share most of their `gits:`/`toolchains:`/ `install:`/`copy_files:`
content and differ only in small ways.

A derived target's `sdk.yml` carries two distinct kinds of content:

- **New entries** unique to this target: added directly to the normal
  `gits:`/`toolchains:`/`install:`/`copy_files:`/`variables:` lists and maps,
  exactly as in a target with no `extends:` at all. Scalar sections
  (`envsetup`/`build`/`test`/`clean`/`flash`/`help`/`build_folder`/`direnv`/
  `phases`) are plain whole-value overrides of the base's value. The phase
  targets can opt in to including the base's value with `${{ INHERIT }}` (see
  below). `makefile_include:` follows the same rule. cim always replaces
  `build_folder:` as a whole. To layer fragments across levels, mark gits
  `fragments: true` (see [Build fragments of a derived
  target](#build-fragments-of-a-derived-target)).
- **`overlay:`** (a key on the same `sdk.yml`): `remove:`/`keep:`/`modify:`
  operations against content *inherited* from the base. No `add:` key exists
  here — anything new goes directly in the preceding sections instead.

```yaml
# sdk.yml
extends: example        # shorthand form
# extends: example@v2.0 # shorthand with a pinned version (branch/tag)
# extends:               # structured form, for a base target that lives
#   target: example      # in a different manifest source than this one
#   version: v2.0
#   source: https://github.com/org/other-manifests

gits:
  - name: hello-world    # brand new repo, not present in "example"
    url: https://github.com/octocat/Hello-World.git
    commit: master

overlay:
  gits:
    modify:
      - name: git-sandbox  # inherited from "example"; only override build:
        build: |
          @echo "Custom build message"

  toolchains:
    remove:
      - sh.rustup.rs        # drop a toolchain inherited from "example"

  variables:
    set:
      GREETING: "Hello!"    # add/override a variable
    remove:
      - SOME_INHERITED_VAR
```

`extends.source` accepts the same forms as `--source` (see [Manifest
source formats](#manifest-source-formats)). `cim` resolves a relative path
there from the directory you run `cim` in, not from the manifest that
declares it, so `source: ../base-manifests.git` works only when you run
from the right place. Use an absolute path or a `file://` URL instead.

Merge order per list section is always fixed: **remove** (against the
base only) → **combine** (base-after-removal plus this target's own new
`sdk.yml` entries — a name or `dest` collision here is a hard error) →
**`modify:`** (against the combined result). `remove:`/`modify:` entries
that don't exist, and `sdk.yml` entries that collide with an inherited
name, are hard errors rather than silent no-ops.

#### Inheriting only part of a base: `keep:`

By default a derived target inherits everything from its base, including
whatever the base adds later: a new repository in the base shows up in every
target that extends it, and the derived target has to remove it if it doesn't
want it. A target that uses a small part of a large base can list what it keeps
instead. Each section (`gits`, `toolchains`, `install`, `copy_files` by `dest`,
`variables`) takes `keep:` as an alternative to `remove:`:

```yaml
extends: base-sdk
overlay:
  gits:
    keep:                  # only these of the base's repositories
      - build
      - zephyr
  toolchains:
    keep: []               # none of the base's toolchains
```

cim drops every base entry that isn't listed, so entries the base adds later
aren't inherited. The target's own entries aren't affected. `keep:` happens in
the remove step: `modify:` still works on kept entries, and cim removes
references to install steps that `keep:` drops, as it does for `remove:`. A
kept name the base doesn't have (any more) is an error, and you can't combine
`keep:` and `remove:` in one section. A section without `keep:` inherits
everything, as before. A `keep:` with nothing after it's an error too, as it
would look like "keep nothing" but inherit the whole base: write `keep: []` to
keep nothing.

cim drops any entry you leave out of `keep:` before it adds the target's own
entries, so the target can define an entry with the same name (or `dest:`)
itself and replace it. You won't see a `remove:` in the file: the entry is
missing from `keep:`.

#### Following base changes on purpose: pinning the base

`extends: base-sdk` follows the base target's default version, so every change
to the base reaches the derived target at once. To take base changes only when
you choose to, pin the base to a tag and bump it deliberately:

```yaml
extends: base-sdk@v2026.10   # or the structured form's version:
```

Before bumping, compare the merged result for the old and the new base with
[`cim release --flatten`](#flattening-a-target), for example by temporarily
pinning each version, flattening a workspace for each, and running `diff -r` on
the two outputs. Look for a new base entry with the same name (a repository,
toolchain or install step) or `dest` (a `copy_files:` entry) as one the derived
target defines itself. `cim init` and `cim update` stop with an error on that
until the target renames its own entry, or drops it and changes the base's with
`overlay: modify:`. A variable is the exception: the derived target's own value
wins.

`makefile_include:` follows the same rule as the phase targets: a derived
`makefile_include:` replaces the base's, and `${{ INHERIT }}` as an item of
`files:` or `exclude:` stands for the base's items at that position. This
matters for a shared base target extended by different independent derived
targets, since each can add its own `-include` directives and auto-discovery
exclusions while keeping what the base set, and can leave the base's exclusions
out to bring those fragments back:

```yaml
makefile_include:
  files:
    - ${{ INHERIT }}        # the base's includes
    - include team-a.mk
  exclude:
    - ${{ INHERIT }}        # keep the base's exclusions
```

For now, a derived `makefile_include:` without `${{ INHERIT }}` still has the
base's entries merged in first (exact duplicates skipped), as in earlier
releases, and cim prints a warning. A later release makes that a plain
replacement, so add `${{ INHERIT }}` to keep the base's entries.

The phase targets (`envsetup:`, `build:`, `test:`, `clean:`, `flash:`, `help:`
and the [custom phases](#custom-phases)) follow one rule: if the derived target
defines one, it replaces the base's value as a whole, both `commands:` and
`depends_on:`. If it doesn't define one, it inherits the base's unchanged. To
extend the base's value instead of replacing it, put `${{ INHERIT }}` as a list
item of `commands:` or `depends_on:`, where the base's items belong:

```yaml
# example/sdk.yml (base)
build:
  depends_on: [sdk-envsetup]
  commands:
    - make all

# derived sdk.yml
extends: example
build:
  depends_on:
    - ${{ INHERIT }}        # sdk-envsetup, from the base
    - install-extra-tool
  commands:
    - echo "before the base build"
    - ${{ INHERIT }}        # make all, from the base
    - ./post-process.sh
```

`commands:` and `depends_on:` are independent: using `${{ INHERIT }}` in one
doesn't inherit the other. To drop an inherited item, leave out `${{ INHERIT
}}` and list the ones you want. `${{ INHERIT }}` must be a list item of its own
(not part of a longer command), is an error in a target that doesn't declare
`extends:` and anywhere outside the phase targets (custom phases included) and
`makefile_include:`, and expands to nothing if the base has no such section. In
a chain it stands for the already merged value of the level below. You can't
use `INHERIT` as a `variables:` name. It always inserts the base's list as one
block, with no way to inherit all but one of its commands.

For now, a derived `envsetup:` that uses `${{ INHERIT }}` nowhere is still
merged as in earlier releases, and cim prints a warning: the base's
`depends_on:` come first, followed by the derived target's own (exact
duplicates skipped), and an `envsetup:` without commands keeps the base's
commands. A later release makes that a plain replacement, as for the other
phase targets, so add `${{ INHERIT }}` to keep the base's items.

Each item of `commands:` becomes one Makefile recipe line, and Make runs every
line in its own shell. A multi-line shell construct (`if`/`else`, a loop) must
use a trailing `\` and `;` to join lines, as in any Makefile, and a `cd`
doesn't carry over to the next line. In a block string (`commands: |`) `${{
INHERIT }}` is just a line of its own, and an inherited block that contains
such a construct stays intact. Don't end the line before `${{ INHERIT }}` with
`\`, since Make would join it with the first inherited line.

#### Build fragments of a derived target

A derived target often needs other build steps than its base, in the base's
`<git>.mk` fragments or in fragments of its own. Rather than forking the base's
fragment repository onto a branch, keep only the fragments the target adds or
changes in a small repository of its own, and mark it `fragments: true`:

```yaml
extends: base-sdk
gits:
  - name: build-my-target          # holds only this target's fragments
    url: https://example.com/build-my-target.git
    commit: main
    fragments: true
```

The base marks its own fragment repository the same way. The derived target's
gits come after the base's in the merged `gits:`, and the later marked git
wins, so for each repository cim uses the derived target's `<git>.mk` when it
has one. Every other repository keeps the base's fragment, and the base's
fragment repository keeps following its own branch. If the base still uses
`build_folder:` (or the default `build/`) instead of a marked git, mark that
git from the derived target with `overlay: gits: modify:` and `fragments:
true`. Once you mark any git, `cim makefile` ignores `build_folder:`, so the
base's fragments would otherwise go missing. `build_folder:` itself has no `${{
INHERIT }}`: a derived value replaces the base's. A fragment of the derived
target can replace the base's, or `include` it and add to it:

```makefile
# build-my-target/zephyr.mk
include $(WORKSPACE)/build/zephyr.mk     # keep the base's zephyr-* targets

zephyr-flash:
	west flash -d $(WORKSPACE)/out/zephyr
```

`cim makefile` reads the fragment in use, and any shadowed one it includes, to
find the `<git>-<phase>` targets for the `sdk-<phase>` targets. A fragment that
doesn't include the base's one hides the base's targets. Make warns when a
recipe appears twice, so add new targets in the derived fragment instead of
redefining the base's.

cim warns about fragments that went missing, since otherwise the only sign is a
workspace without `<git>-<phase>` targets or a `make` error far from the cause.
While merging, it warns when the base has a git that provides fragments and
`keep:` or `remove:` left none in the result. `cim makefile` warns when you
configure fragments but none exist, and when a `depends_on:` of a phase target
or a `build_depends_on:` of a repository names a `<git>-<phase>` target that no
fragment in use and no `makefile_include:` file defines.

When an overlay removes an install step with `install: remove:`, cim also drops
the base's references to it (`install-<name>` in the phase targets'
`depends_on` and in the gits' `build_depends_on`), so the Makefile has no
prerequisite without a rule. cim skips this when the derived target defines a
new install step with the same name. cim leaves a reference in the derived
target's own `sdk.yml` unchanged.

`os-dependencies.yml`/`python-dependencies.yml` are also per-level: each level
of the `extends:` chain can have its own copy (not merged, just copied and
processed independently), so `cim install os-deps`/ `cim install pip` install
packages from every level found in the workspace.

To leave out packages of the base's files, the derived target's `overlay:`
takes `os_dependencies:` and `python_dependencies:` sections with `remove:` or
`keep:`, like the other sections:

```yaml
overlay:
  python_dependencies:
    remove:
      - pyadi-iio          # in the base's python-dependencies.yml
  os_dependencies:
    keep: [git, make]      # of the base's packages, only these
```

cim names a package without its version, extras or marker (`bcrypt` for
`bcrypt==5.0.0`, and Python compares names as pip does). cim drops it from
every profile of every Python file, and every distro of every OS file, of the
levels below the one that declares the overlay. The declaring level's own file
stays unchanged, so you can remove a package from the base and list it again
there. As elsewhere, a name the base doesn't have is an error, and you can't
combine `keep:` and `remove:` in one section. `cim install` and `cim release
--flatten` apply them alike.

`cim init` never flattens an `extends:` chain to disk — it copies every level's
original files into the workspace verbatim so they stay independently
recognizable and re-editable. The originally requested target keeps the bare
`sdk.yml`/`os-dependencies.yml`/ `python-dependencies.yml` names at the
workspace root. cim copies each ancestor's own files into a
`.cim/target-overlays/` subfolder (nested under the same `.cim/` directory
already used for per-git Python venvs) with a `<target>-` prefix (for example
`.cim/target-overlays/example-sdk.yml`,
`.cim/target-overlays/example-os-dependencies.yml`), keeping the workspace root
uncluttered:

```bash
ls -a $HOME/dsdk-overlay-example
# sdk.yml                     <- overlay-example's own manifest
#                                (extends: example, overlay: remove/modify)
# os-dependencies.yml         <- overlay-example's own OS package list
# .cim/target-overlays/
#   example-sdk.yml            <- example's original manifest, copied verbatim
#   example-os-dependencies.yml <- example's OS package list, copied as-is
```

See
[`targets/overlay-example`](https://github.com/joabech/cim-manifests/tree/main/targets/overlay-example)
in the public manifests repository for a complete, working example that extends
`targets/example`.

#### Flattening a target

`cim release --flatten DIR` writes a target and its whole `extends:` chain as
one standalone target, without `extends:` or `overlay:`. Use it to publish a
target without the base targets it extends. It runs from an initialized
workspace, resolves the chain from the manifest source recorded there, and
freezes every repository to the commit cloned:

```bash
cd ~/dsdk-overlay-example
cim release --flatten /tmp/overlay-example-flat
# sdk.yml                  <- the merged manifest
# os-dependencies.yml      <- every level's file combined, base first
# python-dependencies.yml
# .cim.yml                 <- exposes the target as a manifest source
# extra.mk, src/, ...      <- local copy_files sources, from the level
#                             that declared them
```

The merge is the same one `cim init` does. In the combined dependency files,
cim merges keys, joins lists without duplicates, and for any other value the
derived level wins. `${{ VAR }}` references stay as written, and comments don't
carry over. cim lays out the `sdk.yml` for reading: a blank line between
entries and a banner before each section, unless you set `no_dividers = true`
under `[build]` in the user config (the same setting as for the generated
Makefile). cim doesn't copy files of entries removed with `overlay: remove:`.
The output directory must be new or empty. `--force` replaces it.

The root `.cim.yml` lists the target next to its `sdk.yml`, so the output works
as a manifest source: `cim init -t NAME -s DIR`, `cim list-targets -s DIR` and
a further `cim release --flatten` work on it without `--manifest-path`. It
names only the flattened target, never its bases. To publish the target in a
manifest repository instead, copy the output into its `targets/NAME/` folder
(without `.cim.yml`).

---

## Examples

### Basic workflow

```bash
# List available targets
cim list-targets

# Initialize workspace
cim init --target optee-qemu-v8 --workspace ~/optee

# Install dependencies and toolchains
cd ~/optee
cim install os-deps --yes
cim install toolchains
cim install pip

# Generate Makefile and build
cim makefile
make sdk-build
make sdk-test
```

The same example, but using `--install` which runs the individual install
automatically after setting up the workspace.

```bash
# List available targets
cim list-targets

# Initialize workspace
cim init --target optee-qemu-v8 --workspace ~/optee --install

# Install dependencies and toolchains
cd ~/optee
make sdk-test
```

### Custom manifest

```bash
# Create manifest structure
mkdir -p my-manifests/targets/my-sdk

# Create sdk.yml
cat > my-manifests/targets/my-sdk/sdk.yml << 'EOF'
build:
  - make -j$(nproc)

gits:
  - name: myproject
    url: https://github.com/myorg/myproject.git
    commit: main
EOF

# Initialize from custom manifest
cim init --target my-sdk --source ./my-manifests
```

---

### Experimental features

### Docker

The `docker create` command generates a Dockerfile that downloads `cim` from
GitHub Releases and runs `cim init` to set up the workspace inside the
container. You can run it from anywhere — no source tree or cross-compilation
required.

```bash
# Generate Dockerfile
cim docker create --target optee-qemu-v8

# Build and run
docker build -t sdk-dev .
docker run -it sdk-dev
```

Options:
- `--target` (`-t`): target name (required)
- `--source` (`-s`): manifest source URL or local path
- `--version` (`-v`): target version (branch or tag)
- `--distro` (`-d`): base Docker image (default: `ubuntu:22.04`)
- `--output` (`-o`): output Dockerfile path (default: `Dockerfile`)
- `--force` (`-f`): overwrite existing Dockerfile

---

## Development of the docs scripts

Development mode watches the source code and applies your changes as you edit.

### Install the web compiler

If you care about the web scripts (`js modules`) and style sheets (`sass`),
install `npm` first. Otherwise, skip this section.

With `doctools` cloned alongside this repository, install the `npm`
dependencies at the **doctools** repository root:
```
cd ../doctools
npm install rollup \
    @rollup/plugin-terser \
    sass \
    --save-dev
```

### Install doctools

Still at the **doctools** repository root, do a symbolic install:
```
pip install -e . --upgrade
```

### Launch the servers

In two terminals, launch `adoc serve` to watch the doc:

```
cd docs
adoc serve
```

Then, in the second, the source code watcher:

```
wget https://raw.githubusercontent.com/analogdevicesinc/analogdevicesinc.github.io/refs/heads/main/dev_server.py
python3 dev_server.py
```

This way, changes to `./scripts` and `./style` are re-evaluated.

---

## Contributing

Contributions are welcome. Please read [CONTRIBUTING.md](CONTRIBUTING.md)
before submitting a pull request. Sign off all commits (`git commit -s`) per
the [Developer Certificate of Origin](DCO).

## License

This project uses the Apache License 2.0. See the [LICENSE](LICENSE) file for
details.
