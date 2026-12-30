# Changelog

All notable changes to Pier are listed here, newest first.
The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and
versions follow [Semantic Versioning](https://semver.org/).

Binaries for every version are on the [Releases](https://github.com/joveptesg/Pier/releases) page.
Update a running panel from **Settings → Updates**.

## [Unreleased]

## [1.10.3] - 2026-12-30

### Changed
- Removing a server opens the same form as the other deletions: type the name
  and, unless **Settings → Security** says otherwise, your account password. The
  form lists the services on that server, which the panel would no longer manage.
  `DELETE /api/v1/servers/{id}` now takes the password in its JSON body.

## [1.10.2] - 2026-12-30

### Changed
- Deleting a Git source opens the same form as deleting a project or a service:
  type the name and, unless **Settings → Security** says otherwise, your account
  password. The form lists the services deployed from the source, whose next
  deploys would fail without it. `DELETE /api/v1/sources/{id}` now takes the
  password in its JSON body.

## [1.10.1] - 2026-12-30

### Added
- **Connect GitHub** can connect an organization: choose **Organization**, enter
  its name, and Pier creates the GitHub App there, so its repositories appear in
  the list. Before, the App always went to your personal account and saw only
  the repositories of that account. You have to be an owner of the organization;
  each one becomes a source of its own.

### Fixed
- **Start**, **Restart**, **Redeploy**, **Force deploy** and the button on the
  "Environment changes not applied" banner now deploy catalog services with the
  environment variables you saved. Only **Save & Redeploy** did; the others
  started the service with the old values, and a deploy that had failed because
  of a quote in a value kept failing after the update to 1.10.0.
- Centrifugo: `CENTRIFUGO_CLIENT_ALLOWED_ORIGINS` can be a list with commas.
  Centrifugo splits it on spaces only, so with commas it let in just the last
  origin and refused the others with 403. For a service that already runs with
  such a list, press **Save & Redeploy** on its Environment tab.

## [1.10.0] - 2026-12-26

### Added
- Deploy by git tag. On a service's **Git** tab, **Deploy on** can be set to
  **Push of a tag** with a tag name or a pattern (`v*`, `frontend-v*`, `*`), so
  production can follow release tags while staging follows `main`. Existing
  services keep deploying from their branch.
  - An existing tag can be picked and deployed on the **Git** tab, and a tag in
    the deployment history can be deployed again.
  - Works with GitHub and GitLab webhooks; in GitLab, enable **Tag push
    events**. GitHub sends no webhook when more than three tags are pushed at
    once.
  - The API takes `deploy_strategy` and `git_tag_pattern` in the git settings
    and `tag` in deploy requests, and lists tags at
    `GET /api/v1/resources/{id}/git/tags`.
- A domain can be sent to a chosen service and port. **Route to** is in both
  the add and the edit dialog when there is more than one port to choose from.
  **Automatic** stays the default and shows where the domain goes. The API field
  is `target_port`.
- A service can be created from a private repository through a GitHub or GitLab
  source with an access token, not only through a GitHub App: pick the source,
  the repository and the branch in the form.
- The page of a GitHub or GitLab source lists the repositories the source can
  open, as it does for a GitHub App.
- The page of a GitHub or GitLab source shows the webhook URL and secret with
  steps for adding the webhook to a repository. One webhook per repository
  serves all services deployed from the source; the secrets of single services
  keep working.

### Changed
- The deployment history shows the commit that was built for every deploy from
  git; manual deploys used to show a made-up id.
- A deploy that was cancelled, or overtaken by a newer one, while it was still
  building no longer replaces the running containers when its build ends.

### Fixed
- The deploy API builds the `branch` or `ref` it is given. It used to record it
  and build the service's configured branch. If your CI sends a branch other
  than the configured one, that branch is what gets deployed from now on.
- Deleting a branch on GitHub or GitLab no longer starts a deploy.
- **Save** on the page of a git source saves the name and the URL, and a token
  that expired or was regenerated can be replaced there. The button used to
  report success and save nothing.
- The **Git** tab shows the git source a service uses. It used to read
  **None (public repo)** although a source was set.
- Pushes through a GitHub App deploy services whose git settings were saved in
  the panel. Saving gave the service a secret of its own, and the App's pushes
  were rejected.
- Switching a git service from a Dockerfile to Docker Compose no longer fails
  with `port is already allocated`: the container of the old build is removed
  when the new stack starts. Containers of services that were renamed or removed
  in the repository's compose file are removed on deploy too; volumes are kept.
- In a stack of several services a domain always opens the container that owns
  the port it is routed to. It could reach the first container by alphabet
  instead, even when the domain was bound to another service. A domain that is
  not bound to a service opens the first web service in the compose file and
  skips databases and brokers.
- Renaming a service in a compose file keeps its port and domains. The port used
  to stay on the old name, so it was not published, a domain could not be bound
  to the new name, and replicas were recreated all at once.
- In a stack of several services the **Domains** tab lists domains that are not
  bound to a service too. They used to be missing there, so they could not be
  edited. A domain whose service is gone can be sent to another one.
- **Internal Network** of a stack of several services shows the address of each
  service's own container. Every line used to name the first container.
- Adding a second service on the same container port to a stack of one service
  keeps the published port on the service that had it.
- A stack of several services without `ports:` gets the ports its images expose
  published on the right service.
- **Sources → Add source** saves a source again. Every attempt used to end with
  an error, with an access token as well as with GitHub App credentials.
  Required fields left empty are marked in red.
- A GitHub source with an access token lists the private repositories the token
  can open, and all of them rather than the first hundred.
- The "Docker is older than 29.10" banner goes away as soon as Docker has been
  updated from the panel; it used to stay until the page was reloaded.
- Catalog services deploy when an environment variable or a password contains
  a double quote or a backslash. The deploy used to fail with
  `yaml: line N: did not find expected key`. A quote you escaped by hand as
  `\"` to get around this now reaches the service with the backslash.

## [1.9.0] - 2026-12-22

### Added
- The panel warns when Docker is older than 29.10: a banner on every page for
  the server the panel runs on, and a note on the server page for each remote
  server. Pier still works with older Docker, but a future update will require
  Docker 29.10 or newer.
- **Settings → Updates** now shows Traefik, Docker and system packages next to
  Pier, for the server the panel runs on, and updates each with a button:
  - Docker is updated from its own package repository. All containers restart,
    so the panel says so and asks first; those that ran before are started
    again, those that were stopped stay stopped.
  - System packages (Ubuntu and Debian) can be installed all at once or
    security updates only. The list shows what changes; containers are not
    restarted, and the page says when the server needs a reboot.
  - Docker packages held with `apt-mark hold` are left alone, and
    `/etc/pier/self-update.disabled` turns all of these buttons off.
  - An update cut off by a reboot is shown as such, and the same button
    finishes it.

  Servers get the service behind the Docker and system buttons with their next
  Pier update.
- Administrators see the number of waiting updates in the header, next to the
  version. It counts Pier, Traefik, Docker, and the system when it has security
  updates or needs a reboot.

### Changed
- HTTPS requests the panel makes (update checks, Git providers, notifications,
  the npm registry proxy) now trust the server's system certificate store
  instead of a list built into Pier. A certificate authority added to that
  store, such as a company CA, is now trusted. The installer sets up the
  `ca-certificates` package this needs.
- Bundled libraries moved to new major versions, among them the Docker client,
  the template engine, the HTTP client and the two-factor (TOTP) library.
- Updating Pier also updates BuildKit and railpack, which until now stayed at
  the version of the first install. The build cache and the memory limit are
  kept. `PIER_SKIP_RAILPACK=1` is now remembered for later updates;
  `PIER_SKIP_RAILPACK=0` turns it back on.
- "Auto-check for updates" now works: Pier checks every six hours. Turned off,
  there is no background check and no number in the header.
- The panel keeps running when Docker is stopped or fails to start. If Pier
  starts before Docker, it sets up Traefik and container networks as soon as
  Docker answers; until now that took a restart of Pier.

### Removed
- The "Update Mode" setting (automatic, notify, manual). It was saved but never
  had any effect; updates are installed only when you press the button.

### Fixed
- The container list on a server's page shows container names again; the
  Name column had been empty since 1.3.0.

## [1.8.2] - 2026-12-22

### Changed
- Fresh installs, and the proxy Pier sets up on new remote servers, use
  Traefik v3.8.3. A running proxy is updated from the panel as before.
- Catalog versions refreshed: Elasticsearch and Kibana 9.6.0 (replaces 9.5.7),
  ClickHouse 26.12 (replaces 26.11), Centrifugo v6.10.6, Qdrant 1.20.4,
  Audiobookshelf 2.39.0, Terraria vanilla 1.4.6.2, Supabase Postgres
  17.12.0.010. PostGIS can now be created on PostgreSQL 19 (`19-3.7`).
- The pgvector versions of PostgreSQL (`18-pgvector`, `19-pgvector`) now use
  pgvector 1.0.0. An existing pgvector database moves to it the next time its
  service is recreated; then run `ALTER EXTENSION vector UPDATE;` in each
  database that uses the extension. pgvector 1.0 turns on iterative index scans
  for HNSW by default, which can change the speed of queries that filter by
  distance.
- Bundled dependencies updated; the BuildKit builder used by Auto-build is
  v0.35.2 on new installs.

### Fixed
- The live log stream on a service's Logs tab no longer shows every new line
  twice after the stream was paused and resumed or another stack service was
  picked. Refreshing used to hide it only until the next line arrived.
- An env export to S3 storage no longer fails on a single dropped connection
  to the storage: the upload is retried, as database backups already were.

### Security
- Catalog versions with security fixes: Matrix Synapse v1.167.1, Portainer
  2.45.6, Gotify 3.2, Grafana 13.4.0, Gitea 28.5. Updating existing services of
  these kinds to the new version is recommended.

## [1.8.1] - 2026-12-20

### Fixed
- The domain of a RabbitMQ service now opens its management UI. It used to
  route to the AMQP port, so the domain answered with an error. RabbitMQ
  services created earlier get the right route when Pier starts after the
  update; nothing has to be done by hand.
- The Ports list on a service page shows the domain next to the port the domain
  actually routes to, instead of always next to the first port.

## [1.8.0] - 2026-12-19

### Security
- Hardened how file paths and names from service settings are handled: the
  compose file, Dockerfile and root directory of a git service must stay
  inside the cloned repository, and a new service name may not contain `/`, `\`,
  control characters or start with a dot. Existing services keep their
  names. Repository addresses and commit ids from webhooks are now always
  passed to git as values, never as options. Updating is recommended.
- A webhook push whose signature matches no service is now turned away
  before Pier contacts the repository, so forged pushes no longer cause
  git fetches.

### Changed
- Image downloads in deploy logs read like wget: a few lines per image with
  the percentage, a progress bar, the size and the speed, then how long the
  pull took, instead of a line for every layer every moment. Pier downloads
  a stack's images itself before starting it; an image it cannot download is
  left to Docker Compose, as before, so a deploy never fails because of this.
- Deploy logs and the action history are shown in a dark terminal-style
  block with line numbers and colours: sizes, times and numbers in orange,
  progress, paths, quoted names and success words in green, links
  underlined, stage headers in blue, errors in red and warnings in yellow.
  Colours a tool printed itself are kept, and "Copy log" still copies plain
  text.

### Fixed
- Scaling now works for services deployed from git that build from a
  Dockerfile or with Railpack. "Apply" on the Scaling tab used to fail with
  "Catalog has no docker section". The replicas run on the main server,
  where the image is built. A git push, redeploy or restart keeps all of them
  instead of going back to one container.
- Services deployed from git with their own docker-compose file can be
  scaled too. The replicas copy the compose service the domain routes to,
  even when the file sets a `container_name` or a fixed host port; the image
  is built once and Traefik balances the domain across all copies. Other
  services of the stack keep one container. Changing the number of replicas
  starts or stops only the copies added or removed, so the running
  containers keep serving. The service needs a domain before it is scaled.
- Redeploying a service that runs as several replicas, by a git push or the
  Redeploy button, no longer takes its domain down. The new image is built
  first, then the replicas are replaced one at a time: each leaves the
  Traefik route, is recreated, and comes back once it accepts connections
  on its port, while the others keep serving. Before, every replica was
  recreated at once and the domain answered 502 for several seconds. Pier
  waits for a new replica as long as its container keeps running, up to 30
  minutes, so a slow start (Rails, a JVM, migrations at start) is fine. If
  the new version stops, restarts or never answers, the deploy is marked
  failed with the container's last output, and the replicas already replaced
  are returned to the previous version one at a time, so the whole service
  keeps running the previous version with all its replicas. A service with
  one container is redeployed as before.
- Pier rewrites a service's Traefik route file in one step. Traefik could read
  the file while it was half written, drop the service's domains and answer
  404 for a couple of seconds, which could happen whenever a route changed,
  for example on a deploy or a domain edit.
- A scaled service keeps its load-balanced route when it is redeployed or
  its domains are edited. Before, the route was rewritten to point at a
  single container, and requests failed until scaling was applied again.
- The Scaling tab of a service that was never scaled showed its running
  container as "0/1 running".
- Services created from "Public Repository" or "Private Repository (Deploy
  Key)" with a Dockerfile now have their repository, branch and build method
  filled in on the Git tab. Before, only the first deploy used the
  repository: a push deployed nothing, a redeploy rebuilt the first copy of
  the code, and scaling was refused until the Git tab was filled in by hand.
  Services created this way earlier still need the Git tab filled in once.
- A service from "Private Repository (Deploy Key)" built with
  docker-compose failed every deploy after the first with "Host key
  verification failed": the first deploy deleted its key. The key is now
  kept beside the stack's directory instead of inside it, which also keeps it
  out of the image build context. Keys of existing services move there on
  their next deploy.
- Cloning over SSH with a deploy key no longer writes "Could not stat
  .ssh: Permission denied" and "Failed to add the host to the list of known
  hosts" to the deploy log.
- Monorepo services with a root directory: "docker-compose.yml in git" and
  "Re-read ports from git" now read the compose file from the service's own
  directory, as the deploy does. They used to fail with an internal error, or
  read the file of the same name at the repository root.
- The Logs tab of a service shows the log right away instead of "No output
  yet" until the stream was started; while the log is loading it says so.
  Opening the Logs or Domains tab of a git service no longer clones its
  repository: the list of services comes from the deployed compose file.
- The Details card on a service's Overview wraps a long image name or
  project ID instead of running past the card's right edge.

## [1.7.8] - 2026-12-15

### Fixed
- Promoting a server to a standalone panel now carries the services' secrets
  over: environment variables, registry passwords and notification settings
  were unreadable on the new panel, and a redeploy started apps without their
  environment.
- Importing a promotion bundle no longer stops with a database error: the
  promoted server's services land on the new panel's own server, and data
  that belongs to projects left on the old panel is skipped.

### Security
- The promotion bundle is encrypted with a transfer password you set in the
  promote dialog. The new panel asks for it on `/setup`, and only someone who
  knows it can create the first admin there.

### Changed
- The manual promotion bundle download is a `POST` that takes the transfer
  password; a bundle file is imported when the password is entered on `/setup`
  of the new panel (or at once with `PIER_TRANSFER_PASSWORD` set).

## [1.7.7] - 2026-12-15

### Added
- **Backups → Pier** tab for the instance owner: the daily archives of Pier
  itself, a **Create now** button and a download that always asks for the
  account password, since an archive holds the key that decrypts every secret
  in the panel. Only the owner sees the tab and can use its API.
- `pier restore <archive>` puts such an archive in place on a new or rebuilt
  server: database, `.env`, panel certificate and Let's Encrypt certificates.
  It checks the whole archive first, refuses to run while Pier is running and
  keeps every file it replaces. See "Restoring Pier" in INSTALL.md.

### Changed
- The service log (`journalctl -u pier`) now records every request that ends
  in a server error, with its route, status and time taken. To log every
  request, set `PIER_LOG_LEVEL=info,pier::request_log=debug`. Secrets in
  URLs, such as invitation links, are never written to the log.
- Background jobs (alerts, scheduled backups, certificate and DNS checks,
  session cleanup and others) restart on their own if one crashes, and the
  crash is logged with the job's name. Before, a crashed job stayed stopped
  until Pier was restarted.
- `/api/v1/health` now reports `"status": "degraded"` when Docker does not
  answer, the database is unusable, or a background job keeps crashing, and
  lists such jobs in `failing_tasks`. It still answers HTTP 200.
- The daily copy of Pier's own state is now one archive,
  `backups/system/pier-YYYYMMDD-HHMMSS.tar.gz`, and besides the database and
  `.env` it holds the panel's TLS certificate, which agents on other servers
  are tied to, and the Let's Encrypt certificates. The last 7 archives are
  kept. Copies in the old format are removed once 7 archives exist.

### Fixed
- A schedule whose run crashed was skipped as "still running" on every later
  run until Pier was restarted.
- When creating an app from a Git repository, a Dockerfile, Railpack or a
  Docker Compose file, the form offered a target server, but the app was always
  built and run on the main server whatever was picked. The form now says so
  instead of offering the choice. Apps of these types already created are not
  affected.
- The daily copy of Pier's own database and `.env` (kept in
  `backups/system/` under the data directory) was skipped on a day Pier was
  restarted, so a server updated more than once a day never got one. Pier now
  checks every hour and takes a copy when the newest one is a day old.

### Security
- Daily copies of Pier's database, and the one-time copy taken before
  encryption was turned on, could be read by any user on the server. They are
  now readable by the Pier service only, including copies made before this
  update. Updating is recommended.

## [1.7.6] - 2026-12-15

### Added
- The panel is now available in German. Pick "Deutsch" in the language
  switcher; browsers set to German get it by default. The translation is
  machine-made, so corrections from native speakers are welcome.

### Fixed
- `pier --version` started a second copy of the server instead of printing
  the version. `pier`, `pier-agent` and `pier-net-helper` now answer
  `--version` and `--help` and refuse unknown arguments without starting;
  before, a stray `pier-net-helper --version` run as root could take over the
  running helper's socket.

## [1.7.5] - 2026-12-15

### Added
- Updates from the panel can be turned off on a server you manage by hand,
  such as a source build or a fork, so the official release is never
  installed over it. Install with `PIER_DISABLE_SELF_UPDATE=1`, or create
  `/etc/pier/self-update.disabled`; checking for new versions keeps working.
  Suggested in #19.
- The panel is now available in Russian, Brazilian Portuguese, Japanese and
  French. Pick the language from the switcher in the header or on the login
  page; the browser language is used by default. These translations are
  machine-made, so corrections from native speakers are welcome.

### Fixed
- The Spanish and Chinese panels no longer show some recent screens in
  English: database user privileges, deployment history, the init-process
  option and the update-helper warnings are now translated.
- Choosing a language on the login page could make signing in fail in
  Chrome, which kept returning to the login page, and the language picked in
  the switcher was sometimes ignored. Both came from browsers sending cookies
  as separate headers over HTTP/2.
- Starting, stopping or restarting a container showed a garbled message
  ("Container stoped"); each action now has its own message in every language.
- The hint about inline comments in environment variables was cut off
  halfway, and counts of domains, user databases and replicas got an English
  "s" appended in the Chinese panel.
- Counts in the panel now use each language's plural forms ("1 container",
  "3 контейнера", "5 контейнеров") and relative times ("5 min ago") are
  written in the panel language.
- Status words appeared in English in translated panels: in messages, such
  as a schedule run that "succeeded", and on service, container, server,
  backup and task badges ("running", "completed", "database"). They are now
  translated. The page also tells the browser its language, so spell-check
  and screen readers use the right one.
- The Security page logged script errors in the browser console before the
  two-factor status had loaded.
- A service removed from a stack's compose file kept running after the next
  deploy, holding its image on disk. Deploys now remove such leftover
  containers (volumes are kept). Stacks whose compose file sets its own
  top-level `name:` are left as before, since that name can be shared with
  another stack.
- **Clean all** in Settings → Cleanup skipped the *Unused images* row, which
  is usually where most of the space is (images of deleted services), and then
  reported "Nothing to clean". It now removes those images too, using the same
  rules as the row's own button: anything a container, service or rollback
  still needs is kept.

## [1.7.4] - 2026-12-14

### Security
- The MySQL driver of the database browser (`sqlx` 0.9) now uses `rsa` 0.10,
  closing the last open dependency advisory.

### Fixed
- A cleanup command that was killed (for example while the panel restarts)
  showed "Cleanup failed" with no reason; it now says how the command ended.

## [1.7.3] - 2026-12-14

### Security
- Updated third-party dependencies to close all open advisories against Pier's
  lockfile, including fixes in `zip`, `lettre`, `rustls`, `rustls-webpki`,
  `aws-lc-sys`, `quinn-proto`, `ammonia`, `tar`, `cookie`, `bcrypt` and `zstd`.
  Update recommended.
- The bundled SQLite is updated (`rusqlite` 0.44) to pick up an upstream SQLite
  security fix.
- `jsonwebtoken` moved to 10.x. Pier only signs tokens with it (GitHub App), so
  the advisory against 9.x did not apply, but the old line is no longer patched.

### Changed
- GitHub release notes are now taken from this changelog.

## [1.7.2] - 2026-12-14

### Added
- Catalog: Centrifugo, a real-time messaging server (WebSocket, SSE, HTTP API),
  with generated API and token keys and an admin UI.
- Catalog: Bugsink can use a linked PostgreSQL database picked in the deploy form.

### Fixed
- The projects list threw a JavaScript error for languages whose text contains an
  apostrophe, which also broke the redirect after deleting a service.

## [1.7.1] - 2026-12-05

### Fixed
- AmneziaWG healthcheck.
- Protocol and pgvector switches no longer appear for services on remote servers.

## [1.7.0] - 2026-12-05

### Added
- Catalog refresh, wg-easy with AmneziaWG, a protocol choice (TCP/UDP) for ports,
  and pgvector for PostgreSQL.
- S3: virtual-hosted-style addressing, multipart uploads for exports, and a
  warning before large backups.

### Changed
- Redeploys run detached from the browser request.
- SHA-256 commit ids are accepted as real git SHAs.

### Fixed
- Streamed uploads failed on Ceph-based S3 stores.
- Build-cache prune now actually reclaims disk space.
- The installer resumes and retries interrupted downloads.

## [1.6.0] - 2026-11-17

### Added
- System → Backups page, several backup schedules per database, and scheduled
  env exports.
- Catalog: Berth audiobook server.

### Fixed
- Enrolling a node no longer fails with 401 in the install script.
- An unreachable GitHub API no longer aborts the install at the Railpack step.
- Berth always deploys the latest image.

## [1.5.3] - 2026-10-16

### Added
- Settings → Export tab, per-project export, and a Danger Zone block.

## [1.5.2] - 2026-10-16

### Added
- Emergency export of env variables and databases as an encrypted zip.

### Changed
- Fresh installs use Traefik v3.7.14.

### Fixed
- Running git apps were reported as missing.

## [1.5.1] - 2026-10-08

### Fixed
- Databases get real passwords and role privileges, and report honest statuses.
- The same public port could be bound twice on one container.

## [1.5.0] - 2026-10-05

### Changed
- Catalog service versions refreshed; fresh installs use Traefik v3.7.13.

### Fixed
- Bitnami-based clusters, and MongoDB on newer kernels.

## [1.4.3] - 2026-10-03

### Added
- Root self-updater: updating from the panel also refreshes the helper and
  systemd units. Older nodes need a one-time migration, see the install docs.

### Fixed
- A panel action could leave Traefik stopped.

## [1.4.2] - 2026-09-28

### Added
- Containers can run with an init process as PID 1, with a per-service toggle.

### Changed
- Panel pages no longer issue every API call twice.

### Fixed
- The installer installs Docker via get.docker.com, so Debian works, and ships
  `lib-swap.sh` with `curl | bash` installs.
- Logs load on arrival and the stream no longer dies silently.
- Published ports could be silently unpublished on multi-service stacks.
- An inline empty network map in compose produced a duplicate key.

## [1.4.1] - 2026-09-14

### Security
- Hardened secret comparison and agent and webhook authentication. Update
  recommended.

### Added
- Collapsible sidebar groups.

### Fixed
- Deploys stream their log, survive the browser leaving, and stuck deploys settle.
- Generated stacks join `pier-net` and are no longer published to the world.
- Port allocation checks the host first and never gives a compose stack a port
  it did not ask for.
- Image cleanup protects every image a compose stack declares.
- The Clean buttons show what they will delete.
- Errors say why an action failed instead of "Internal error".
- Snapshot backups, the ACME contact email, real IPv4 detection and honest
  healthchecks.

## [1.4.0] - 2026-08-27

### Added
- Catalog: Kasm browser and desktop workspaces.

## [1.3.7] - 2026-08-22

### Fixed
- A port published to the world is never reported as private.

## [1.3.6] - 2026-08-21

### Added
- Canvas: scalable architecture layout with collapsible groups.
- A versioned GitHub release is published whenever the version changes.

### Fixed
- Postgres data was lost when its container was recreated.
- Env and compose updates now sync the on-disk state with the database.
- Compose stacks get Pier labels, real CPU usage and their ports in metrics.
- Update errors show their actual text, and the panel explains why the helper is
  unavailable.

## [1.3.0] - 2026-06-26

First versioned release.

[Unreleased]: https://github.com/joveptesg/Pier/compare/v1.10.3...HEAD
[1.10.3]: https://github.com/joveptesg/Pier/compare/v1.10.2...v1.10.3
[1.10.2]: https://github.com/joveptesg/Pier/compare/v1.10.1...v1.10.2
[1.10.1]: https://github.com/joveptesg/Pier/compare/v1.10.0...v1.10.1
[1.10.0]: https://github.com/joveptesg/Pier/compare/v1.9.0...v1.10.0
[1.9.0]: https://github.com/joveptesg/Pier/compare/v1.8.2...v1.9.0
[1.8.2]: https://github.com/joveptesg/Pier/compare/v1.8.1...v1.8.2
[1.8.1]: https://github.com/joveptesg/Pier/compare/v1.8.0...v1.8.1
[1.8.0]: https://github.com/joveptesg/Pier/compare/v1.7.8...v1.8.0
[1.7.8]: https://github.com/joveptesg/Pier/compare/v1.7.7...v1.7.8
[1.7.7]: https://github.com/joveptesg/Pier/compare/v1.7.6...v1.7.7
[1.7.6]: https://github.com/joveptesg/Pier/compare/v1.7.5...v1.7.6
[1.7.5]: https://github.com/joveptesg/Pier/compare/v1.7.4...v1.7.5
[1.7.4]: https://github.com/joveptesg/Pier/compare/v1.7.3...v1.7.4
[1.7.3]: https://github.com/joveptesg/Pier/compare/v1.7.2...v1.7.3
[1.7.2]: https://github.com/joveptesg/Pier/compare/v1.7.1...v1.7.2
[1.7.1]: https://github.com/joveptesg/Pier/compare/v1.7.0...v1.7.1
[1.7.0]: https://github.com/joveptesg/Pier/compare/v1.6.0...v1.7.0
[1.6.0]: https://github.com/joveptesg/Pier/compare/v1.5.3...v1.6.0
[1.5.3]: https://github.com/joveptesg/Pier/compare/v1.5.2...v1.5.3
[1.5.2]: https://github.com/joveptesg/Pier/compare/v1.5.1...v1.5.2
[1.5.1]: https://github.com/joveptesg/Pier/compare/v1.5.0...v1.5.1
[1.5.0]: https://github.com/joveptesg/Pier/compare/v1.4.3...v1.5.0
[1.4.3]: https://github.com/joveptesg/Pier/compare/v1.4.2...v1.4.3
[1.4.2]: https://github.com/joveptesg/Pier/compare/v1.4.1...v1.4.2
[1.4.1]: https://github.com/joveptesg/Pier/compare/v1.4.0...v1.4.1
[1.4.0]: https://github.com/joveptesg/Pier/compare/v1.3.7...v1.4.0
[1.3.7]: https://github.com/joveptesg/Pier/compare/v1.3.6...v1.3.7
[1.3.6]: https://github.com/joveptesg/Pier/compare/v1.3.0...v1.3.6
[1.3.0]: https://github.com/joveptesg/Pier/releases/tag/v1.3.0
