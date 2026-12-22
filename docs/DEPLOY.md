# Deploying to the NAS

**Pull-based.** GitHub builds and tests every commit on its own machines; the NAS
checks the registry every few minutes and deploys what GitHub marked as ready.
Nothing on the NAS listens for GitHub, and no container on it holds the Docker
socket.

```
PR ─▶ CI (GitHub's machines: fmt, clippy, tests ∥ Docker build, side by side)
        │ you merge
        ▼
push to main ─▶ CI again ─▶ publishes ghcr.io/fedeparg/sound-meme-bot:<sha>
                          ─▶ tests AND image green? → moves :latest and :production
                             (docs-only merges skip all this)
                                        │
NAS, every 5 min (cron) ◀───────────────┘ pulls :production
   digest changed? ─▶ docker compose up -d with the image pinned by digest
                    ─▶ checks the bot stays up for 20 s
                    ─▶ failed? rolls back to the previous image and alerts
```

Why: the old setup ran a self-hosted GitHub runner on the NAS with the Docker
socket mounted, which is root on the host. On a public repo, one approved
malicious PR was enough to own the NAS. Now the repo can only change **which
image** runs, never **how** it runs.

## What lives where

| | Where | Changed by |
|---|---|---|
| Code, Dockerfile, CI | This repo | PRs |
| The image and its `:production` tag | ghcr.io | CI on `main` only (or the rollback button below) |
| Compose file used in production, bot's `.env` (tokens), deploy script, cron | The NAS, outside the repo | The owner, by hand |

The production compose file is a copy of [`compose.yaml`](../compose.yaml) without
`build:`, with the image set by digest. **A change to `compose.yaml` here (limits,
volumes, environment) does not reach production by itself**: copy it to the NAS by
hand. Same for new environment variables: add them to the NAS's `.env`.

## The gate

`:production` only moves in the `Tag latest and production` job of
[`ci.yml`](../.github/workflows/ci.yml): after both the tests and the image build
passed, on a `push` to `main`, in this repository. PRs, forks and other branches
never reach it. The `production` environment still holds the NAS bot's token for
the [yt-dlp update](../.github/workflows/ytdlp-update.yml) notifications.

The image is public (the code is too), so the NAS pulls it without credentials.

## Rollback

- **From GitHub:** Actions → **Set production image** → Run workflow with an older
  commit's full SHA. It checks that the commit is on `main` and that its CI passed,
  then points `:production` at it; the NAS deploys it on its next check. The next
  merge moves `:production` forward again.
- **On the NAS** (also works when GitHub is down): pin a commit, or pause deploys.
  The steps are in the NAS-side README.
- **Automatic:** if a new image doesn't stay up, the NAS goes back to the image it
  was running, alerts the owner, and skips that image until `:production` moves.
  Caveat: the bot runs its database migrations at startup. If the new image
  migrated the database before failing, the older image may refuse to start on
  it; then fix forward or restore `data/` from the appdata backup.

Docs-only commits have no image (CI skips them on `main`): pick the SHA of the
latest green **CI** run instead.

## Moving from the runner (once)

Merging the change that introduced this doesn't change the running deploy: the
old [`deploy.yml`](../.github/workflows/deploy.yml) keeps deploying through the
runner until the repository variable **`PULL_DEPLOY`** is `true`. The cutover:

1. Merge; wait for CI on `main` to tag `:production`.
2. Install the deploy script, compose file and `.env` on the NAS (NAS-side README).
3. Settings → Secrets and variables → Actions → **Variables** → New repository
   variable: `PULL_DEPLOY` = `true`. The runner deploy stops here.
4. Run the NAS script once by hand and check the bot; then enable its cron.
5. Remove the runner container from the NAS and the runner from Settings →
   Actions → Runners; remove this repo from the runner's access token.
6. Later, in a follow-up PR: delete `deploy.yml`, and the `TELOXIDE_TOKEN`
   secret and the `DATA_PATH`, `ADMIN_ID`, `STORAGE_*`, `MAX_*` variables from
   the `production` environment (keep `NOTIFY_BOT_TOKEN` and `NOTIFY_CHAT_ID`:
   the yt-dlp update uses them).

To undo the cutover before step 5: delete `PULL_DEPLOY` (the runner deploys
again) and disable the NAS cron.

## Logs

`docker logs -f sound-meme-bot-sound-meme-bot-1` on the NAS for the bot; the
deploy script logs to the NAS's system log and alerts through Unraid's
notifications.

## Repository settings (unchanged)

| Setting | Where | Value |
|---|---|---|
| Fork PR approval | Settings → Actions → General → *Approval for running fork pull request workflows from contributors* | **Require approval for all outside collaborators** |
| `production` environment | Settings → Environments | *Deployment branches and tags*: **Selected branches → `main`** |
| Protect `main` | Settings → Rules → Rulesets (or Branches) | Require a pull request; require status checks `fmt, clippy, tests` and `Docker image`; block force pushes. |

With the runner gone, an approved malicious PR can no longer run anything on the
NAS. It still runs on GitHub's machines with the PR's read-only token, so keep
reading `.github/` changes before approving outside PRs.
