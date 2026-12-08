# Deploying to the NAS

The same pattern as Sextante: a **self-hosted GitHub runner** on the NAS deploys
`main` after CI passes. Differences: the runner **pulls the image CI already built
and tested** for that exact commit (it compiles nothing), and secrets live in a
`production` **environment** that only `main` can use.

```
PR ─▶ CI (GitHub's machines: fmt, clippy, tests ∥ Docker build, side by side)
        │ you merge
        ▼
push to main ─▶ CI again ─▶ publishes ghcr.io/fedeparg/sound-meme-bot:<sha>
        │                   (and :latest once the tests pass; docs-only merges skip all this)
        │ green?
        ▼
deploy (NAS runner) ─▶ writes .env from the production environment
                     ─▶ docker compose pull + up -d   (image :<sha>)
                     ─▶ checks the bot stays up for 20 s
```

> ## ⚠️ Public repo + self-hosted runner
> Anyone can open a PR, and GitHub runs **the PR's own workflow files**. A PR could
> add a job with `runs-on: [self-hosted, sound-meme-bot]` and run code on the NAS
> (the runner has the Docker socket, which is root on the host). Labels route jobs;
> they don't protect anything.
>
> Your protection is setting 1 below: outside PRs run nothing until you click
> **"Approve and run"**. Read a PR, including any `.github/` changes, before you
> ever approve it. If in doubt, don't approve: CI runs again on `main` after you merge.

## 1. Repository settings (once)

| Setting | Where | Value |
|---|---|---|
| Fork PR approval | Settings → Actions → General → *Approval for running fork pull request workflows from contributors* | **Require approval for all outside collaborators** |
| `production` environment | Settings → Environments → New environment | Name `production`. *Deployment branches and tags*: **Selected branches → `main`** |
| Protect `main` | Settings → Rules → Rulesets (or Branches) | Require a pull request; require status checks `fmt, clippy, tests` and `Docker image`; block force pushes. **No** required approvals (you can't approve your own PR). |

## 2. Secrets and variables (in the `production` environment)

Settings → Environments → `production`:

| Name | Kind | What |
|---|---|---|
| `TELOXIDE_TOKEN` | Secret | The bot's token from @BotFather |
| `NOTIFY_BOT_TOKEN` | Secret | Your NAS bot's token (storage warnings) |
| `NOTIFY_CHAT_ID` | Variable | Chat where the NAS bot writes to you |
| `ADMIN_ID` | Variable | Your Telegram user ID (can rename/delete any sound) |
| `DATA_PATH` | Variable | Optional. Default `/mnt/user/appdata/sound-meme-bot/data` |
| `STORAGE_LIMIT_MB`, `STORAGE_WARN_MB`, `MAX_CLIP_SECONDS`, `MAX_JOBS` | Variable | Optional. Defaults 1024, 800, 20, 3 |

Your own user ID: message @userinfobot, or send anything to the bot and check its log.
Keep a copy of both tokens in your password manager. The deploy writes them into a
`.env` with mode 600 on the runner and deletes it at the end of the job.

## 3. The runner (a container on the NAS)

Its own runner with its own label, so it never picks up Sextante's jobs (or the other way round):

```yaml
services:
  github-runner-sound-meme-bot:
    image: myoung34/github-runner:latest
    container_name: github-runner-sound-meme-bot
    restart: unless-stopped
    environment:
      - TZ=Europe/Madrid
      - RUNNER_NAME=sound-meme-bot-runner
      - REPO_URL=https://github.com/Fedeparg/sound-meme-bot
      - ACCESS_TOKEN=<fine-grained PAT, this repo only, Administration: read/write>
      - RUNNER_SCOPE=repo
      - EPHEMERAL=1          # a fresh runner for every job: nothing carries over
      - LABELS=sound-meme-bot
    volumes:
      - /var/run/docker.sock:/var/run/docker.sock   # ⚠️ root-equivalent on the host
```

The bot's data lives at `DATA_PATH` on the host, not inside the runner, so it
survives runner restarts and redeploys. Back up that folder with the rest of appdata.

## 4. First deploy, updates, rollback

- **First time:** `workflow_run` triggers only exist once `deploy.yml` is on `main`.
  After merging, open Actions → **deploy** → **Run workflow** (branch `main`, SHA
  empty). From then on every merge to `main` deploys by itself.
- **Rollback:** Actions → deploy → Run workflow with an older commit's full SHA.
  CI publishes an image for every commit on `main` that changes code, and the
  NAS also keeps the previous one locally.
- **Docs-only commits have no image** (CI skips them on `main`). If the newest
  commit on `main` only changed docs, "SHA empty" fails to find its image: give
  the full SHA of the latest green **CI** run on `main` instead.
- **Logs:** `docker logs -f sound-meme-bot-sound-meme-bot-1` on the NAS.
- **Image is private?** The workflow logs in to ghcr.io with its own short-lived
  token, so it works either way. To make the image public (the code is public anyway):
  GitHub → your profile → Packages → sound-meme-bot → Package settings → Change visibility.
