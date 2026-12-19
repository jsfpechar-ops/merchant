# Prompt for the coding AI — Step 0: Set up GitHub

*Run this on **your personal computer**, signed in to **your personal GitHub account** (not a work account or work machine). Unzip `merchant-full.zip`, open the folder inside it (named `repo`; you can rename it to `merchant`) in Cursor / Claude Code, and paste everything below the line.*

---

You are setting up the GitHub repository `jsfpechar-ops/merchant` for a new private project. The local folder is a git clone with real history. **Don't rewrite history, and don't force-push.**

## Before anything else

1. Check that the GitHub CLI is installed and signed in as the repo owner: `gh auth status`. If it isn't, run `gh auth login` (browser, HTTPS) and stop until I've finished signing in.
2. **Never use, print or store a personal access token in any file, command or commit.** Use only the `gh` login.
3. Check the folder:
   - `git status` is clean
   - the current branch is `chore/initial-scaffold`
   - `git log --oneline` shows 6 commits on top of the remote's "Initial commit"
   - `git remote -v` points to `https://github.com/jsfpechar-ops/merchant.git`
   - run `git grep -nE "gh[p]_[A-Za-z0-9]{20,}|github_[p]at_|AKI[A][0-9A-Z]{16}|BEGIN (RSA|OPENSSH|EC) PRIVATE KEY"` and `git log -p | grep -cE "gh[p]_[A-Za-z0-9]{20,}"` (both must find nothing) and **stop and tell me** if it finds anything

## 1. Push the work and open the first PR

- `git fetch origin` and confirm `origin/main` is still just the "Initial commit". If it has more commits, rebase the branch on `origin/main` (no force-push needed, the branch is new) and tell me what changed.
- Push `chore/initial-scaffold` and open a PR into `main`, titled "Initial scaffold and architecture docs". Fill the description from the commit messages and list the docs in `docs/`.
- **Don't merge it yet.** CI must run first (step 4).

## 2. Repository settings (`gh repo edit` / `gh api`)

- Visibility: **private** (verify; never change it).
- Merges:
  - allow **squash merging only**, with the PR title as the commit title
  - delete branches after merge
  - allow auto-merge
  - always suggest updating PR branches
- Disable the wiki and projects-classic. Keep Issues on and Discussions off.
- Under Actions:
  - allow GitHub-owned and verified-creator actions only
  - default `GITHUB_TOKEN` permissions **read-only**
  - Actions may **not** approve pull requests

## 3. Protect `main` with a ruleset (not legacy branch protection)

Create a repository ruleset named `main` that targets the default branch, with these rules:

- require a pull request before merging:
  - 0 approvals for now (solo developer), but **require conversation resolution**
  - dismiss stale approvals
- require status checks to pass, with branches up to date: the job `rust` from `.github/workflows/ci.yml`. Add it after CI has run once on the PR, so the check name exists.
- block force-pushes and deletions
- require linear history
- bypass list: empty (not even admins)

Show me the final ruleset JSON.

## 4. Security features

Enable what the plan allows, and **tell me what isn't available on this plan** instead of failing:

- Dependabot alerts, Dependabot security updates (`.github/dependabot.yml` already exists)
- secret scanning and **push protection** (on private repos this may need a paid GitHub plan or add-on)
- private vulnerability reporting
- code scanning default setup if available (Rust support may be limited; skip quietly if unsupported)

## 5. Files to add (in a second branch `chore/github-hygiene`, its own PR)

- `.github/pull_request_template.md` with the sections **What / Why / How to test / Docs updated? / Risks**
- `.github/ISSUE_TEMPLATE/`:
  - `bug.yml` (what happened, expected, steps, shop/platform, screenshots)
  - `feature.yml` (problem, proposal, which doc section it affects)
  - `config.yml` that disables blank issues
- `.github/CODEOWNERS` with `* @<my GitHub username>` (get it from `gh api user --jq .login`)
- `SECURITY.md`: how to report a vulnerability privately; no public issues for security
- `.editorconfig`, and `rust-toolchain.toml` pinned to the current stable with `rustfmt` and `clippy`
- `deny.toml` for `cargo-deny` (advisories: deny; licences: allow MIT, Apache-2.0, BSD-2/3-Clause, ISC, Unicode-3.0, Zlib, MPL-2.0; bans: warn on duplicates)
- Extend `.github/workflows/ci.yml` with a `cargo deny check` step, `permissions: contents: read` at the top, and `concurrency` that cancels superseded runs on the same branch. **Keep the job id `rust`**, because the ruleset depends on it.

## 6. Environments and secrets (structure only, no values)

- Create environments `staging` and `production`. `production` requires my approval (add me as required reviewer) and allows deployments only from `main`.
- **Don't create any secrets.** List in the PR description which secrets will be needed later (e.g. `R2_ACCESS_KEY_ID`, `SENTRY_DSN`, `DEPLOY_SSH_KEY`) and where (environment vs repo).

## 7. Planning: labels, milestones, issues, board

- **Labels:**
  - `type:` bug / feature / chore / docs / security
  - `area:` sdk / collector / pipeline / analytics / api / dashboard / autopilot / advisor / mcp / connector-shoptet / connector-shopify / web-embed / infra / observability
  - `priority:` p0 / p1 / p2
  - `good first task`
- **Milestones** from `docs/ARCHITECTURE.md` §15 and `docs/AGENTIC.md` §11:
  1. Foundation
  2. SDK v1
  3. Dashboard + analytics v1
  4. Shoptet connector
  5. Custom reports + sponsors
  6. More formats + Shopify
  7. Stage 2 infrastructure
  8. Agentic phase A / B / C
- **Issues:** one issue per numbered item in `docs/prompts/01-foundation.md` ("Your task" 1–10), in milestone *Foundation*. Use clear titles, acceptance criteria copied from the prompt, and labels. Also create one issue per bullet of `docs/TRAFFIC-QUALITY.md` "Build order" step 1.
- A **GitHub Project** (new Projects, owned by the account/org) named "merchant roadmap", with columns Backlog / Next / In progress / In review / Done, a Milestone field, and every created issue added.

## 8. Report back

Give me a short summary:

- the PR links
- settings applied
- security features enabled and not available
- the ruleset JSON
- the number of issues and milestones created
- anything you skipped and why

**Don't merge any PR.** I'll review and merge.
