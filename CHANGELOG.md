# Changelog

All notable user-visible changes to Switchy will be documented in this file.

Format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).
Internal / repo-level changes (spec conventions, build identity, agent-facing
structure) are tracked separately in `CHANGELOG_INTERNAL.md`.

## [Unreleased]

## [1.0.52] — 2026-12-17 — Each request leaves as the account it carries

Windows installer: download `Switchy_1.0.52_x64-setup.exe` (or the `.msi`) below and run it. The installer isn't code-signed, so Windows SmartScreen asks you to confirm: choose More info, then Run anyway.

macOS (Apple Silicon): download `Switchy_1.0.52_aarch64.dmg` below, open it and drag Switchy into Applications. The app isn't signed, so macOS blocks the first launch: right-click Switchy in Applications and choose Open, or run `xattr -dr com.apple.quarantine /Applications/Switchy.app`.

### Added

- **Each card has a local address of its own.**
  `http://127.0.0.1:15721/card/<card id>` as a base URL is served by
  that card alone, with its own credential and through its own route,
  whatever key the request carries, and the app stays on its account.
  The id can be cut to its first 8 or more characters. A card with a
  key also passes the rest of its provider's API through with that key:
  Gemini's Files API (uploads of any size, reads, deletes), model lists,
  token counts. Scripts and tests address a card this way and carry no
  key.
- **Login alerts.** A Codex or Claude login the provider refuses, a
  Claude login within a day of its deadline, and a request carrying a
  key no card holds run a command you choose (`set_login_alert_command`
  on the control routes) with one line naming the card, the account, the
  reason and how to sign it in again. Each event alerts once per run and
  is always written to the log.
- **An account at its limit is read again every eight hours.** While
  rotation is on, a pooled Claude or Codex account at its limit has its
  usage read again every eight hours, on its own login and route, so a
  reset made early (on claude.ai, or the provider's own) is noticed and
  the account serves again. The read sends no model request and spends
  no quota.

### Changed

- **A model request leaves as the card whose credential it carries.** A
  request carrying a card's key is served by that card, through its
  route, and the app stays on its account. A request carrying a key that
  is no card's is refused (403 `credential_matches_no_card`) instead of
  being sent on. Requests with no key, or with Switchy's own placeholder
  or a sign-in login, go to the pool as before. A card's usage read
  leaves through the card's own route too.
- **No request goes to a pooled account at its switch-away limit.**
  While the pool rotates an app's accounts, a request goes only to
  accounts below their limit for its model. With every account there,
  Switchy answers 429 itself, sends nothing upstream and gives the
  soonest reset (Claude gets a rate limit error, Codex its usage limit
  error), instead of running the accounts to 100 %.
- **A subscription account with room serves before a relay.** Relay and
  API-key cards now rank behind every Claude or ChatGPT sign-in account
  below its limit, so a relay no longer takes over while an Official
  account still has room.
- **A request for a model the account is out of moves; the app stays.**
  When the app's account is at its limit for one model only (such as
  Fable's week), that request is served by another account and the app
  stays where it is, so requests for other models keep their account and
  Claude no longer switches back and forth on each Fable request.
- **Claude Code's tunnels leave by the login they carry.** Only Claude's
  own hosts take the Claude card's proxy through Claude Code's tunnels;
  git, npm, curl and the other programs Claude Code starts take the
  route they would with no account proxy. After a switch, a running
  Claude Code keeps sending the previous account's login on its calls
  outside the API until its next turn; those calls now leave through the
  exit of the account whose login they carry, on Windows and in WSL,
  instead of the new account's exit.
- **SOCKS5 proxies get host names.** A `socks5://` proxy is handed the
  host name to resolve, not an address resolved on this machine.

### Fixed

- **A Claude card whose login lapsed is passed over.** When Anthropic
  refused a card's renewal, Switchy kept serving from it and every
  pooled Claude session stopped on "Login reached its time limit". A
  card whose login is refused or past its deadline now goes behind every
  other account until it is signed in again, and Claude moves off it at
  once, before Claude Code tries to renew the dead login.
- **Quota readings survive a restart.** After a restart the pool held no
  readings, so accounts at 100 % looked fresh and were sent requests. It
  now starts from the last readings it kept, before serving anything.
- **A relay out of balance is held at its limit.** A Claude relay that
  refuses requests for a used-up balance used to stay in use. Claude now
  moves on at the first such refusal, and the relay is held at its limit
  until its balance reads above zero again.
- **A reset is noticed when it happens.** Codex turns over the WebSocket
  and a card's usage read now update the pool's readings, so an account
  whose week was reset early serves again instead of being refused as
  spent. A reset of an account's week also clears the per-model windows
  that end with it, such as Fable's, which used to stay at their limit
  until the old week's end.

## [1.0.51] — 2026-11-20 — Each Claude login has one renewer

Windows installer: download `Switchy_1.0.51_x64-setup.exe` (or the `.msi`) below and run it. The installer isn't code-signed, so Windows SmartScreen asks you to confirm: choose More info, then Run anyway.

macOS (Apple Silicon): download `Switchy_1.0.51_aarch64.dmg` below, open it and drag Switchy into Applications. The app isn't signed, so macOS blocks the first launch: right-click Switchy in Applications and choose Open, or run `xattr -dr com.apple.quarantine /Applications/Switchy.app`.

### Fixed

- **A Claude login is no longer lost to two renewals at once.** A
  refresh token works only once. Claude Code and the proxy both renewed
  a login five minutes before its access token ran out, and when they
  posted the same token together both were refused and the login was
  gone ("Login expired · Please run /login"). Each Claude login now has
  one renewer. A login no Claude Code install holds is renewed by the
  proxy. A login one install holds, on Windows or in WSL, is renewed by
  that install: the proxy keeps presenting the old access token, takes
  the install's renewal, and renews itself only once the access token
  has run out with no renewal, or after a 401 that no renewal answers
  within five seconds. A login both Windows and WSL hold is renewed by
  Switchy between ten and five minutes before it runs out, ahead of
  both, and written to both. Every renewal Switchy makes is written to
  each install whose saved login carried the token it spent.
- **A refused Claude login is not put back.** When Anthropic refuses a
  renewal, Claude Code clears its saved login, and Switchy used to copy
  the other install's copy of the same spent login back into it, again
  and again, sending every session to renew the dead token once more.
  A login is now copied across only when it is a different login of the
  same account, and never onto an install signed in to another account,
  so each install asks for one sign-in.
- **A switch keeps a newer login WSL holds.** A switch made after WSL
  renewed the login of an account Windows was not on overwrote that
  renewal. The switch now files WSL's newer login with its card first.

## [1.0.50] — 2026-11-18 — Relay cards show their balance in dollars

Windows installer: download `Switchy_1.0.50_x64-setup.exe` (or the `.msi`) below and run it. The installer isn't code-signed, so Windows SmartScreen asks you to confirm: choose More info, then Run anyway.

macOS (Apple Silicon): download `Switchy_1.0.50_aarch64.dmg` below, open it and drag Switchy into Applications. The app isn't signed, so macOS blocks the first launch: right-click Switchy in Applications and choose Open, or run `xattr -dr com.apple.quarantine /Applications/Switchy.app`.

### Added

- **A relay card shows what is left on the relay, in dollars.** Every
  ten minutes the card reads its balance with its own key, through the
  balance calls of the panels relays run on: sub2api's `/v1/usage`
  (KuaiAPI), then new-api's and one-api's
  `/v1/dashboard/billing/subscription` less `/v1/dashboard/billing/usage`.
  A relay that counts in units of its own is converted with *Units per
  dollar*, under Balance in the card's Edit dialog; KuaiAPI's 6.5 to the
  dollar is built in. A new-api or one-api key with no limit of its own
  reports no balance, and the card says so; with the account's access
  token (from the relay console's personal settings) and user ID entered
  under Balance, the card reads the account's balance instead (Aiberm).
  A relay that answers none of these calls shows nothing, and a card with
  a usage script shows the script's result.

### Changed

- **Each pooled Claude account presents its own identity.** While the
  proxy has taken Claude over, each request carries the serving
  account's own account id, a device id made for that account (kept in
  `~/.switchy/accounts/<card id>/device_id`) and a session id derived
  from the account and the conversation, so no two accounts show the
  same device or session. Claude Code's settings carry
  `DISABLE_TELEMETRY=1` during the takeover, which stops its event
  logging and feature-flag fetch; sessions started before the takeover
  keep theirs until restarted.
- **The pool moves an app only for a lasting reason about its account.**
  Claude and Codex no longer bounce between two accounts seconds apart.
  Weekly limits that reset within an hour of each other count as the
  same, so the account in use keeps serving. A failure that says nothing
  about the account (a refusal of the request itself, a passing fault on
  the route every account shares) sends that request to the next account
  without switching the app. An account passed over for a limit or for a
  failure of its own is not moved back to until an hour passes.
- **A usage reset is taken at once.** A usage reading up to five points
  below the last one in the same window is a late answer and is ignored;
  one further below is a reset (Anthropic lowers usage without moving the
  window's end), so the account serves again straight away instead of
  after its week rolls over. For ten minutes after a reset, a reading
  more than five points higher is an answer from before it and is
  ignored.

### Fixed

- **Lock in is on every Claude and Codex card, relays included.** The
  lock showed only on subscription logins, so a lock set on a relay or
  API-key card through the control API could be neither seen nor cleared
  in the window. Any Claude or Codex card now shows the control and its
  locked state.

## [1.0.49] — 2026-11-03 — Antigravity sign-ins made from Switchy's PowerShell launcher are kept

Windows installer: download `Switchy_1.0.49_x64-setup.exe` (or the `.msi`) below and run it. The installer isn't code-signed, so Windows SmartScreen asks you to confirm: choose More info, then Run anyway.

macOS (Apple Silicon): download `Switchy_1.0.49_aarch64.dmg` below, open it and drag Switchy into Applications. The app isn't signed, so macOS blocks the first launch: right-click Switchy in Applications and choose Open, or run `xattr -dr com.apple.quarantine /Applications/Switchy.app`.

### Fixed

- **An Antigravity sign-in made with *Open sign-in links manually* on
  now lands on its card.** From `agy` 1.4.12, a session that looks
  remote keeps its login in
  `~/.gemini/antigravity-cli/antigravity-oauth-token` instead of
  Credential Manager, and the PowerShell launcher Switchy uses to show
  the sign-in link makes the session look remote. Switchy found no login
  and left the card empty. It now reads that file when Credential
  Manager holds no login, files the sign-in onto the current card, and
  removes the file whenever it writes Credential Manager.

## [1.0.48] — 2026-11-02 — Each account can have its own switch-away limit

Windows installer: download `Switchy_1.0.48_x64-setup.exe` (or the `.msi`) below and run it. The installer isn't code-signed, so Windows SmartScreen asks you to confirm: choose More info, then Run anyway.

macOS (Apple Silicon): download `Switchy_1.0.48_aarch64.dmg` below, open it and drag Switchy into Applications. The app isn't signed, so macOS blocks the first launch: right-click Switchy in Applications and choose Open, or run `xattr -dr com.apple.quarantine /Applications/Switchy.app`.

### Added

- **Switch away from one account sooner, or later, than the rest.** Open
  an Official Claude or Codex account's Edit dialog and set *Switch away
  at %* under Advanced. When that account's 5-hour or weekly usage
  reaches the number, rotation moves to another account until its limit
  resets; the other accounts keep the pool's setting in Settings → Pool.
  Leave the field empty to use the pool's setting. Picking an account by
  hand still holds it for 10 minutes, so with the pool at 99% an account
  at 96% used to come back once the hold ended; setting it to 90% keeps
  it out until its window resets, without locking anything. The switch
  history names the account's own limit when that was the reason, and
  `GET /switchy/accounts` shows each account's limit as `switchAwayAt`.

## [1.0.47] — 2026-10-26 — Sign an account in without switching to it

Windows installer: download `Switchy_1.0.47_x64-setup.exe` (or the `.msi`) below and run it. The installer isn't code-signed, so Windows SmartScreen asks you to confirm: choose More info, then Run anyway.

macOS (Apple Silicon): download `Switchy_1.0.47_aarch64.dmg` below, open it and drag Switchy into Applications. The app isn't signed, so macOS blocks the first launch: right-click Switchy in Applications and choose Open, or run `xattr -dr com.apple.quarantine /Applications/Switchy.app`.

### Added

- **Sign a Codex or Claude account in while everything keeps running on
  another account.** `sign_in_start` (through `POST /switchy/invoke`)
  returns the account's sign-in link; open it in the browser that account
  signs in from and approve. Codex finishes by itself when the browser
  returns to Switchy; for Claude, pass the code the page shows to
  `sign_in_finish`. `sign_in_status` says when it is done. Switchy makes
  the sign-in exchange itself, through the account's own proxy, checks
  that the login is that card's account, stores it with the card and
  clears its signed-out state. Nothing switches, no `codex login` or
  `/login` runs, and the logins your programs are using are not touched.
  README § Setting up an account from a script has the recipe.

## [1.0.46] — 2026-10-26 — Codex logins renewed in WSL are kept; "at capacity" no longer bounces between accounts

Windows installer: download `Switchy_1.0.46_x64-setup.exe` (or the `.msi`) below and run it. The installer isn't code-signed, so Windows SmartScreen asks you to confirm: choose More info, then Run anyway.

macOS (Apple Silicon): download `Switchy_1.0.46_aarch64.dmg` below, open it and drag Switchy into Applications. The app isn't signed, so macOS blocks the first launch: right-click Switchy in Applications and choose Open, or run `xattr -dr com.apple.quarantine /Applications/Switchy.app`.

### Fixed

- **"Codex is at capacity" reaches Codex instead of switching accounts.**
  OpenAI's capacity refusal is a 429 like a usage limit, and Switchy
  treated it as one: it marked the account spent and sent the request to
  the next account, and with one account really at its limit a request
  could bounce between the two every second or two for as long as the
  capacity problem lasted. Now only a usage-limit refusal moves a request
  to another account; a capacity refusal goes back to Codex, which shows
  it and retries the way it does without Switchy. A request tries each
  account at most once and skips accounts already at their limit.
- **A Codex login renewed in WSL is kept with its account.** Codex renews
  a ChatGPT login itself once it is 8 days old. When a Codex in WSL
  renewed the login of an account Switchy was not serving, the new login
  stayed in WSL's `auth.json` and was overwritten at the next switch, and
  the account later showed as signed out ("refresh token has already been
  used"). Both `auth.json` files, Windows and WSL, are now read for
  renewed logins of every account; a login Switchy renews is written to
  each file holding that account; and Switchy renews a login once it is
  7 days old, so it is normally the one that renews. An account marked
  signed out recovers once either file holds a newer login of it.

## [1.0.45] — 2026-10-25 — Accounts by company: plans, relays and balances, each used where you choose

Windows installer: download `Switchy_1.0.45_x64-setup.exe` (or the `.msi`) below and run it. The installer isn't code-signed, so Windows SmartScreen asks you to confirm: choose More info, then Run anyway.

macOS (Apple Silicon): download `Switchy_1.0.45_aarch64.dmg` below, open it and drag Switchy into Applications. The app isn't signed, so macOS blocks the first launch: right-click Switchy in Applications and choose Open, or run `xattr -dr com.apple.quarantine /Applications/Switchy.app`.

### Changed

- **The sidebar lists companies, not tools.** Claude, OpenAI, Google, Kimi,
  Cursor, Z.ai GLM, MiniMax, DeepSeek, OpenCode and Command Code, plus
  Alibaba Cloud, Tencent Cloud, BytePlus and StepFun once they hold an
  account. A company's page lists its accounts, each with a **Used in**
  row naming the programs it runs in. Settings → General → Homepage
  Display turns companies off.
- **Your subscription sign-ins sit under their company.** Claude accounts
  under Claude, ChatGPT accounts under OpenAI, Antigravity and Gemini CLI
  sign-ins under Google, Kimi Code sign-ins under Kimi, Cursor under
  Cursor, with their usage, pool and lock as before.
- **Relays sit with the company whose program they serve:** relays for
  Claude Code under Claude, for Codex under OpenAI, for Gemini CLI under
  Google, for OpenCode under OpenCode.
- **Programs moved to Settings → Programs:** which account each program
  runs on, its proxy and failover switches, Oh My OpenCode profiles, and
  OpenClaw.
- **Cards you had are filed for you.** A card on a coding plan's endpoint
  becomes that plan's account (the same key in two programs becomes one
  account) and stays in use where it was. A DeepSeek, Moonshot or StepFun
  key set up in a program gets a balance monitor, and its card keeps
  working under Other.

### Added

- **Plan accounts, used where you choose.** Add a Z.ai, MiniMax, Command
  Code, OpenCode Go, Alibaba Cloud, Tencent Cloud, BytePlus or StepFun
  plan with its key and service (international or mainland China), then
  pick Claude Code or OpenCode on its card; the program runs on that
  account. A new key reaches every program it is used in.
- **A Kimi card is your `kimi login`, and its console key is optional on
  the same card**, which then also offers Claude Code and OpenCode and
  shows the membership's quota.
- **Pay-as-you-go balances.** A balance monitor for DeepSeek, Moonshot
  (under Kimi) or StepFun shows what is left and what was spent today and
  this month. It runs nothing.
- **OpenCode Go usage**: the 5-hour, weekly and monthly windows, as
  OpenCode reports them for the whole subscription.
- **Agents can do everything the window and tray do** through the control
  routes, including adding a sign-in card, a plan account or a balance
  monitor, choosing where an account is used, reading its usage, showing
  the window, setting the theme and language, and quitting. The README
  has a recipe for each company.

### Fixed

- **Command Code's usage** now reads its 5-hour and weekly windows where
  Command Code sends them, and adds the month's plan credits, with extra
  credits named in the hover.
- **No form says "API key" any more**; a key is a key.

## [1.0.44] — 2026-10-25 — Coding plans from Z.ai, MiniMax, Kimi, Alibaba Cloud, Tencent Cloud, BytePlus, OpenCode Go and Command Code (withdrawn)

**Withdrawn on 2026-10-25, the day it was published.** The release, its Windows installers and its macOS DMG were taken down; 1.0.43 is the latest release.

### Added

- **Presets for the coding plans of the international services.** The
  Claude Code tab has *Z.ai GLM Coding Plan*, *MiniMax M Plan*, *Kimi Code
  Plan*, *Alibaba Cloud Token Plan*, *Alibaba Cloud Coding Plan*, *Tencent
  Cloud Token Plan*, *BytePlus ModelArk Coding Plan*, *OpenCode Go* and
  *Command Code*; the OpenCode tab has the Z.ai, MiniMax, Kimi, OpenCode Go
  and Command Code ones. Each has the provider's international endpoint and
  the models its own Claude Code guide gives; paste the plan's key and
  enable the card. The README's *Coding plans* section lists the plans,
  prices, keys and terms.
- **Plan quota on the card.** A card made from the Z.ai, MiniMax, Kimi or
  Command Code preset shows how much of its 5-hour, weekly (and for Kimi,
  monthly) window is used and when each resets, read with the card's key.
  It says *Loading...* while the figures are on their way and *No API key*
  when the card has none.

### Changed

- **Kimi Code signs in on kimi.ai.** A new Kimi Code card points Kimi Code
  at the international service, so `kimi login` signs in there, and a
  kimi.ai login now switches between cards the way a kimi.com one does.
- **The DeepSeek preset uses DeepSeek's current models** (`deepseek-flash`,
  as DeepSeek's Claude Code guide sets them).
- **A switch carries a provider's context window.** The context-window,
  subagent-model and experimental-beta settings some providers need in
  Claude Code are written with the provider and removed when you switch
  away from it.

### Fixed

- **MiniMax plan quota** is read from the endpoint minimax.io documents for
  plan keys, and Z.ai's weekly window is no longer shown as a second 5-hour
  one.

## [1.0.43] — 2026-10-25 — Usage badges say when they are loading; Cursor and Antigravity sign-in links stay in the terminal

Windows installer: download `Switchy_1.0.43_x64-setup.exe` (or the `.msi`) below and run it. The installer isn't code-signed, so Windows SmartScreen asks you to confirm: choose More info, then Run anyway.

macOS (Apple Silicon): download `Switchy_1.0.43_aarch64.dmg` below, open it and drag Switchy into Applications. The app isn't signed, so macOS blocks the first launch: right-click Switchy in Applications and choose Open, or run `xattr -dr com.apple.quarantine /Applications/Switchy.app`.

### Fixed

- **A usage badge no longer looks missing while it loads.** A card whose
  usage was still being fetched showed nothing at all, so an Antigravity or
  Cursor card opened after a while away looked as if it had no usage. It now
  shows *Loading...* until the figures arrive, and a tab you return to within
  30 minutes shows the last figures at once while fresh ones are fetched.

### Changed

- **Open sign-in links manually covers Cursor CLI and Antigravity CLI.** With the option on,
  `cursor-agent login` on Windows prints its sign-in link instead of opening
  your default browser, so you can paste it into the browser profile of the
  account you are adding, and `agy` started in PowerShell while signed out
  (as it is after enabling an empty Antigravity card) shows its link instead
  of opening a browser. Open a new terminal after turning it on. Kimi Code
  has no way to stop opening the default browser; it prints the link as
  well, so you can paste it into the right profile.

## [1.0.42] — 2026-10-25 — Quota history

Windows installer: download `Switchy_1.0.42_x64-setup.exe` (or the `.msi`) below and run it. The installer isn't code-signed, so Windows SmartScreen asks you to confirm: choose More info, then Run anyway.

macOS (Apple Silicon): download `Switchy_1.0.42_aarch64.dmg` below, open it and drag Switchy into Applications. The app isn't signed, so macOS blocks the first launch: right-click Switchy in Applications and choose Open, or run `xattr -dr com.apple.quarantine /Applications/Switchy.app`.

1.0.40 and 1.0.41 were not published on their own; their changes are in this release and listed under their own headings below.

### Added

- **Each account's quota is kept over time.** Whenever a Claude or Codex
  answer reports that an account's share of a limit window has moved by a
  whole point, or that a new window has started, Switchy records the reading
  (window, percentage used, reset time) in `switchy.db` for 90 days. How much
  of a week an account had used before it reset can then be looked up later;
  until now the readings were kept only in memory.

## [1.0.41] — 2026-10-24 — Cursor CLI and Antigravity CLI accounts

Windows installer: download `Switchy_1.0.41_x64-setup.exe` (or the `.msi`) below and run it. The installer isn't code-signed, so Windows SmartScreen asks you to confirm: choose More info, then Run anyway.

macOS (Apple Silicon): this release has no `.dmg`; the latest one is `Switchy_1.0.39_aarch64.dmg` in the 1.0.39 release. The new tabs switch accounts only on Windows and Linux (Cursor) and on Windows (Antigravity).

### Added

- **Cursor CLI tab.** Keep several Cursor accounts for `cursor-agent` and switch
  between them. Each card holds one account's login and names its email;
  *Enable* writes that login where `cursor-agent` reads it and leaves your CLI
  settings (approval mode, model and the rest) as they are. The Cursor editor
  keeps its own sign-in and is not affected. Each card shows the account's
  included usage for the billing month (Included, Auto, API) and when it
  resets.
- **Antigravity CLI tab.** The same for `agy`, Google's terminal agent: each
  card holds one Google account's sign-in, kept in Windows Credential Manager
  where `agy` looks for it, and shows that account's remaining quota for
  Gemini, Claude and GPT-OSS models and when it resets. The Gemini CLI tab is
  unchanged.
- **Signing a new account in.** Add a card on either tab, enable it, then sign
  in with `cursor-agent login` or in `agy`; the login is kept with that card.
  A login made while a card is in use is filed with that card, and switching
  away never files one account's login under another account's card.
  *Import current config* on an empty tab makes a card of the account
  signed in now.
- Restart `cursor-agent` or `agy` after a switch; a running session keeps the
  account it started with.

## [1.0.40] — 2026-10-20 — Windows starts Switchy again after a crash

Windows installer: download `Switchy_1.0.40_x64-setup.exe` (or the `.msi`) below and run it. The installer isn't code-signed, so Windows SmartScreen asks you to confirm: choose More info, then Run anyway.

macOS (Apple Silicon): this release has no `.dmg`; the latest one is `Switchy_1.0.39_aarch64.dmg` in the 1.0.39 release. The changes below are for Windows.

### Changed

- **Switchy comes back after a crash.** If Switchy crashes or hangs after
  running for at least a minute, Windows starts it again in the tray, so tools
  routed through the proxy get their endpoint back within moments instead of
  waiting for someone to start it. Quitting Switchy, ending it in Task Manager
  or installing an update does not bring it back.
- **`crash.log` says why the last run ended.** When a run ends without
  shutting down and Windows recorded a crash, the next start adds an entry to
  `~/.switchy/crash.log` with the time, the exception, whether Windows ran out
  of memory then, and where Windows kept the crash dump. A crash caused by
  Windows running out of memory used to leave `crash.log` empty.
- **Less memory per request.** The proxy no longer encodes each request body a
  second time for a debug log line that is switched off.

## [1.0.39] — 2026-10-19 — One click refreshes a Codex terminal

Windows installer: download `Switchy_1.0.39_x64-setup.exe` (or the `.msi`) below and run it. The installer isn't code-signed, so Windows SmartScreen asks you to confirm: choose More info, then Run anyway.

macOS (Apple Silicon): download `Switchy_1.0.39_aarch64.dmg` below, open it and drag Switchy into Applications. The app isn't signed, so macOS blocks the first launch: right-click Switchy in Applications and choose Open, or run `xattr -dr com.apple.quarantine /Applications/Switchy.app`.

### Changed

- **Refresh restarts Codex for you.** Settings → Pool lists *Codex terminals
  need a refresh* with a **Refresh** button for each. Switchy waits until
  Codex in that terminal has finished its reply, quits it, and the terminal
  starts the installed CLI on the same conversation by itself; you no longer
  type `/exit`. In an Orca terminal Switchy quits Codex there as you would
  (Ctrl+C, then `/exit` if it is still open); in any other terminal it ends
  Codex and puts the terminal back as it was. Text typed but
  not sent in that Codex's input box is lost. While a reply is running the
  entry says it is waiting, and the refresh can still be cancelled. Codex
  started before this version gets **Refresh** too when it runs in an Orca
  tab; started before 1.0.38, it comes back on the conversation picker. In
  any other terminal it keeps *Refresh on exit*: queue it, then exit Codex
  yourself. A terminal opened after installing uses the new `codex`
  function.
- **Scripts can refresh a terminal too.** Over the local control routes
  (`POST /switchy/invoke`), `get_codex_terminal_updates` lists the terminals
  that need a refresh, `refresh_codex_terminal` refreshes one and
  `cancel_codex_terminal_refresh` cancels, exactly as the buttons do. They
  replace `get_codex_window_updates` and `set_codex_refresh_on_exit`.

## [1.0.38] — 2026-10-19 — A refreshed Codex window comes back on its own conversation

Windows installer: download `Switchy_1.0.38_x64-setup.exe` (or the `.msi`) below and run it. The installer isn't code-signed, so Windows SmartScreen asks you to confirm: choose More info, then Run anyway.

macOS (Apple Silicon): this release has no `.dmg`; the latest one is `Switchy_1.0.37_aarch64.dmg` in the 1.0.37 release. The change below is for the Windows and WSL `codex` shells.

### Changed

- **Refresh on exit reopens the window's conversation.** A Codex window
  queued for refresh in Settings → Pool used to come back on Codex's
  conversation picker after you exited it. It now comes back on the
  conversation it was showing, with the options it was started with, even
  when other windows have conversations in the same folder. When the window
  has no conversation with a message yet, or has opened more than one, the
  picker still opens. Open a new terminal after installing so it uses the new
  `codex` function.

## [1.0.37] — 2026-10-19 — Closed Codex windows are forgotten

Windows installer: download `Switchy_1.0.37_x64-setup.exe` (or the `.msi`) below and run it. The installer isn't code-signed, so Windows SmartScreen asks you to confirm: choose More info, then Run anyway.

macOS (Apple Silicon): download `Switchy_1.0.37_aarch64.dmg` below, open it and drag Switchy into Applications. The app isn't signed, so macOS blocks the first launch: right-click Switchy in Applications and choose Open, or run `xattr -dr com.apple.quarantine /Applications/Switchy.app`.

### Fixed

- **A Codex window closed by killing its terminal is no longer retried
  forever.** With *Switch Codex's signed-in account* on, a Codex window whose
  terminal was closed before Codex exited (a closed tab, a restarted terminal
  app, a reboot) left its details behind, and Switchy tried to reach every such
  window's server once a minute, all at once, filling the log with refused
  connections. Switchy now forgets a window the first time its server refuses
  the connection, in Windows and in WSL, and logs one line saying so. A window
  that fails for any other reason is still tried again a minute later.

## [1.0.36] — 2026-10-19 — Lock in an account

Windows installer: download `Switchy_1.0.36_x64-setup.exe` (or the `.msi`) below and run it. The installer isn't code-signed, so Windows SmartScreen asks you to confirm: choose More info, then Run anyway.

macOS (Apple Silicon): download `Switchy_1.0.36_aarch64.dmg` below, open it and drag Switchy into Applications. The app isn't signed, so macOS blocks the first launch: right-click Switchy in Applications and choose Open, or run `xattr -dr com.apple.quarantine /Applications/Switchy.app`.

### Added

- **Lock in an account.** Official Claude and Codex cards have a lock icon
  next to the edit button. Click the open lock to lock that account in: it is
  enabled and kept, with no rotation and no automatic switch moving the app
  off it, whatever the switching rules would pick. The closed, highlighted
  lock shows it is locked; click it to unlock, or enable another account.
  The lock survives a restart. Agents can do the same with the `lock_account`
  and `unlock_account` commands.

## [1.0.35] — 2026-10-19 — An agent can drive the whole app

Windows installer: download `Switchy_1.0.35_x64-setup.exe` (or the `.msi`) below and run it. The installer isn't code-signed, so Windows SmartScreen asks you to confirm: choose More info, then Run anyway.

macOS (Apple Silicon): download `Switchy_1.0.35_aarch64.dmg` below, open it and drag Switchy into Applications. The app isn't signed, so macOS blocks the first launch: right-click Switchy in Applications and choose Open, or run `xattr -dr com.apple.quarantine /Applications/Switchy.app`.

### Added

- **Everything the window does, a script or an agent can do.** On Switchy's
  local port (`127.0.0.1:15721`), `GET /switchy/commands` lists every command
  the window uses with its arguments, and `POST /switchy/invoke` runs any of
  them: add, edit, enable or delete providers, change settings, turn the proxy
  and routing on or off, read usage, back up and more. The window and tray
  refresh after a change. Only programs on the same machine can use these
  routes; web pages are refused.
- **The control routes answer from launch.** The local port now opens when
  Switchy starts, whether or not the proxy is on, so an agent can reach the app
  without turning the proxy on first.

## [1.0.34] — 2026-10-13 — Network outages no longer ask you to sign in

Windows installer: download `Switchy_1.0.34_x64-setup.exe` (or the `.msi`) below and run it. The installer isn't code-signed, so Windows SmartScreen asks you to confirm: choose More info, then Run anyway.

macOS (Apple Silicon): download `Switchy_1.0.34_aarch64.dmg` below, open it and drag Switchy into Applications. The app isn't signed, so macOS blocks the first launch: right-click Switchy in Applications and choose Open, or run `xattr -dr com.apple.quarantine /Applications/Switchy.app`.

### Fixed

- **A network outage no longer looks like a broken sign-in.** When Switchy
  could not reach Claude's or ChatGPT's sign-in service to renew an account's
  login, it answered with a login error, and Claude Code asked you to run
  `/login`. It now reports a connection error, so the tools retry and carry on
  once the network is back. A login the service actually rejects is still
  reported as signed out.

## [1.0.33] — 2026-10-12 — Proxy enforcement and advisory region checks

Windows installer: download `Switchy_1.0.33_x64-setup.exe` (or the `.msi`) below and run it. The installer isn't code-signed, so Windows SmartScreen asks you to confirm: choose More info, then Run anyway.

macOS (Apple Silicon): download `Switchy_1.0.33_aarch64.dmg` below, open it and drag Switchy into Applications. The app isn't signed, so macOS blocks the first launch: right-click Switchy in Applications and choose Open, or run `xattr -dr com.apple.quarantine /Applications/Switchy.app`.

### Added

- **Optional proxy requirement.** Pool settings can require a global or local
  proxy, or an active local TUN route, for accounts without their own proxy.
  Leave it off for router-proxied Wi-Fi. Accounts with their own proxy always
  use it.

- **Choose the browser profile for Claude Code and Codex sign-in.** Settings →
  General → *Open sign-in links manually* keeps Claude's link in the terminal
  and makes `codex login` use a link and one-time code in PowerShell, Bash and
  Zsh. Open a new terminal and restart Claude after enabling. Codex requires
  device-code sign-in enabled in ChatGPT security settings; on its initial
  sign-in screen, choose Device Code. Windows, native macOS/Linux and configured
  WSL mirrors are supported. Turning the setting off restores ordinary login.

### Fixed

- **Country lookups run in the background.** A failed lookup or a reported
  region of concern no longer holds or refuses Claude and Codex requests.
  Pool settings show network warnings, including changes in the exit country.
  Configured proxy failures still stop requests without a direct fallback.

- **Request errors keep Claude on the same account.**
  Connection failures, login errors and service errors no longer move Claude
  to another account or restrict its later requests. A passing connection
  fault is retried once on the same route. Quota rotation keeps using your
  configured threshold and visibly selects the next account; an exhausted
  account or model quota can also trigger a switch.

- **An account's own proxy now carries all of that account's traffic while
  Claude is routed.** Claude Code's sign-in, its own login renewals and its
  telemetry go through Switchy's port and leave through the proxy of the
  account in use, and Switchy renews Claude and Codex logins through each
  account's own proxy. If that proxy is down, the connection fails instead of
  going out directly. Restart Claude Code after updating.

- **A Claude or Codex account that is not signed in no longer shows another
  account's usage.** An Official card with no login of its own showed the
  figures of the account in use, and kept showing them after you enabled it;
  it now shows none until you sign it in.

## [1.0.29] — 2026-10-10 — Tools keep working after a restart

Windows installer: download `Switchy_1.0.29_x64-setup.exe` (or the `.msi`) below and run it. The installer isn't code-signed, so Windows SmartScreen asks you to confirm: choose More info, then Run anyway.

macOS (Apple Silicon): download `Switchy_1.0.29_aarch64.dmg` below, open it and drag Switchy into Applications. The app isn't signed, so macOS blocks the first launch: right-click Switchy in Applications and choose Open, or run `xattr -dr com.apple.quarantine /Applications/Switchy.app`.

### Fixed

- **Claude Code and Codex no longer stop working after Windows restarts.**
  A tool routed through the proxy has its settings pointing at Switchy, and
  Switchy did not start at login, so after a restart every agent failed until
  Switchy was opened by hand. While any tool is routed through the proxy,
  Switchy now starts at login, in the tray, and takes the tools over again;
  this also covers a crash or a power cut. With nothing routed, it starts at
  login only when *Launch on startup* is on.
- **The hand-back at a Windows restart can no longer hang without a trace.**
  It could stall on the database or on WSL files while WSL was stopping, past
  the point where its time limit could act, and Windows ended Switchy with the
  tools still pointed at it. It now runs on its own thread with a hard
  4-second limit, hands the Windows settings back before WSL's, and logs each
  step.

## [1.0.28] — 2026-10-09 — `codex resume` with permission flags

Windows installer: download `Switchy_1.0.28_x64-setup.exe` (or the `.msi`) below and run it. The installer isn't code-signed, so Windows SmartScreen asks you to confirm: choose More info, then Run anyway.

macOS (Apple Silicon): download `Switchy_1.0.28_aarch64.dmg` below, open it and drag Switchy into Applications. The app isn't signed, so macOS blocks the first launch: right-click Switchy in Applications and choose Open, or run `xattr -dr com.apple.quarantine /Applications/Switchy.app`.

### Fixed

- **`codex resume` works again with permission flags.** With *Switch Codex's
  signed-in account* on, a Codex window started with
  `--dangerously-bypass-approvals-and-sandbox`, `--approve-for-me`, `-s` or
  `-a` stopped at once on resume with "Permission overrides are not supported
  when resuming a remote task", and so did the conversation picker that opens
  after a refresh. Those flags now go to the window's own Codex server as
  settings, which Codex accepts on resume, so the window opens with the same
  permissions. Open a new terminal after installing.

## [1.0.27] — 2026-10-09 — Claude accounts no longer signed out by WSL

Windows installer: download `Switchy_1.0.27_x64-setup.exe` (or the `.msi`) below and run it. The installer isn't code-signed, so Windows SmartScreen asks you to confirm: choose More info, then Run anyway.

macOS (Apple Silicon): download `Switchy_1.0.27_aarch64.dmg` below, open it and drag Switchy into Applications. The app isn't signed, so macOS blocks the first launch: right-click Switchy in Applications and choose Open, or run `xattr -dr com.apple.quarantine /Applications/Switchy.app`.

### Fixed

- **A Claude account WSL was signed in to no longer ends up signed out.**
  When a switch could not reach WSL, WSL stayed on the earlier account and
  renewed its login on its own, spending the refresh token Switchy held, so
  the account showed "Signed out" and needed `claude /login` again. Switchy
  now takes the newer login from WSL before renewing an account, writes the
  logins it renews to WSL when WSL is signed in to that account, and brings
  back an account already marked signed out once WSL holds a newer login of
  it.
- **WSL stays reachable when `\\wsl$\` stops answering.** Windows reaches a
  WSL distro under two names, `\\wsl$\` and `\\wsl.localhost\`, and one can
  fail while the other still works; switches then left WSL on the old account
  with only a log warning. Switchy now uses whichever of the two answers.

## [1.0.26] — 2026-10-09 — Codex survives a usage limit mid-session; control routes

Windows installer: download `Switchy_1.0.26_x64-setup.exe` (or the `.msi`) below and run it. The installer isn't code-signed, so Windows SmartScreen asks you to confirm: choose More info, then Run anyway.

macOS (Apple Silicon): download `Switchy_1.0.26_aarch64.dmg` below, open it and drag Switchy into Applications. The app isn't signed, so macOS blocks the first launch: right-click Switchy in Applications and choose Open, or run `xattr -dr com.apple.quarantine /Applications/Switchy.app`.

### Fixed

- **Codex no longer stops with "Invalid `previous_response_id`" when an account
  hits its limit.** In an open session Codex sends each later turn as a
  continuation of the previous answer, which only the connection that
  produced it can resolve. When the account refused such a turn for usage,
  the proxy resent it to the next account, which rejected it, and the error
  ended Codex's turn. The proxy now closes the connection instead, and Codex
  retries the turn with the whole conversation on the next account without
  an error.

### Added

- **Control routes on the proxy's port.** `GET /switchy/accounts` shows, for
  Claude and Codex, the current account, the pool's order and each account's
  quota; `POST /switchy/switch` enables an account as its card's *Enable*
  does. A script or an agent can see and change the running app without the
  window.

## [1.0.25] — 2026-10-09 — Rotation uses up the account whose week ends first

Windows installer: download `Switchy_1.0.25_x64-setup.exe` (or the `.msi`) below and run it. The installer isn't code-signed, so Windows SmartScreen asks you to confirm: choose More info, then Run anyway.

macOS (Apple Silicon): download `Switchy_1.0.25_aarch64.dmg` below, open it and drag Switchy into Applications. The app isn't signed, so macOS blocks the first launch: right-click Switchy in Applications and choose Open, or run `xattr -dr com.apple.quarantine /Applications/Switchy.app`.

### Changed

- **Rotation switches back to an account once its five-hour limit resets.**
  An account that reached its five-hour limit was rotated out, and the
  account that took over stayed in use, so the first one's remaining weekly
  quota could run out unused. Among the accounts not at their limit, rotation
  now serves first the one whose weekly limit resets soonest: an account
  rotated out for its five-hour limit takes over again as soon as that limit
  resets, and each account's weekly quota is used before it expires. Usage
  Statistics record such a switch as "Another account's weekly limit resets
  sooner".

## [1.0.24] — 2026-10-06 — Codex 0.160 connects through the proxy

Windows installer: download `Switchy_1.0.24_x64-setup.exe` (or the `.msi`) below and run it. The installer isn't code-signed, so Windows SmartScreen asks you to confirm: choose More info, then Run anyway.

macOS (Apple Silicon): download `Switchy_1.0.24_aarch64.dmg` below, open it and drag Switchy into Applications. The app isn't signed, so macOS blocks the first launch: right-click Switchy in Applications and choose Open, or run `xattr -dr com.apple.quarantine /Applications/Switchy.app`.

### Fixed

- **Codex 0.160 no longer fails with "426 Upgrade Required".** Codex 0.160
  sends its requests over a WebSocket, and the proxy refused it, so every
  start logged "failed to connect to websocket … 426 Upgrade Required" and
  interactive Codex was blocked. The proxy now carries the WebSocket to
  OpenAI on the current account. Switching accounts still reaches an open
  session: the connection moves to the new account at the next turn. When an
  account runs out of quota as a turn starts, the turn goes to the next
  account without an error, as it did before. Usage Statistics count these
  turns as they counted Codex's requests before.
- **Restarting Windows no longer leaves Claude Code pointed at a proxy that
  is not running.** Windows closed Switchy without letting it hand the
  configs back, so after the restart Claude Code, Codex and Gemini still
  called Switchy's address and failed with "Connection refused" until
  Switchy was started again. Switchy now hands them back as Windows shuts
  down: tools opened before Switchy starts go direct, and Switchy takes them
  over again when it starts.
- **Usage Statistics keep a Codex session together.** Codex 0.160 renamed the
  header that carries its session id, so each request was counted as a
  session of its own. Switchy reads the new name.

## [1.0.23] — 2026-10-02 — Codex's built-in image generation works through the proxy

Windows installer: download `Switchy_1.0.23_x64-setup.exe` (or the `.msi`) below and run it. The installer isn't code-signed, so Windows SmartScreen asks you to confirm: choose More info, then Run anyway.

macOS (Apple Silicon): download `Switchy_1.0.23_aarch64.dmg` below, open it and drag Switchy into Applications. The app isn't signed, so macOS blocks the first launch: right-click Switchy in Applications and choose Open, or run `xattr -dr com.apple.quarantine /Applications/Switchy.app`.

### Fixed

- **Codex can generate images again while routed through the proxy.** Codex's
  built-in image tool sends its request to the same address as the model
  call, and the proxy refused it with "HTTP 405 Method Not Allowed", so no
  image came back. The proxy now passes image generation and editing on to
  OpenAI with the current account's login, and the image lands in Codex's
  `generated_images` folder as it does without the proxy.

## [1.0.22] — 2026-10-01 — A network blip no longer moves Claude or Codex to another account

Windows installer: download `Switchy_1.0.22_x64-setup.exe` (or the `.msi`) below and run it. The installer isn't code-signed, so Windows SmartScreen asks you to confirm: choose More info, then Run anyway.

macOS (Apple Silicon): download `Switchy_1.0.22_aarch64.dmg` below, open it and drag Switchy into Applications. The app isn't signed, so macOS blocks the first launch: right-click Switchy in Applications and choose Open, or run `xattr -dr com.apple.quarantine /Applications/Switchy.app`.

### Fixed

- **A one-off connection error retries the same account.** A request that met
  a dropped connection, or a 502, 503 or 504 from the gateway in front of
  OpenAI or Anthropic ("upstream connect error or disconnect/reset before
  headers"), went straight to the next account in the pool, and its success
  there made that account the current one. One blip on a busy evening could
  switch Codex to an account at 99% of its limit and back again later, and
  each switch costs a Claude session on Sonnet 5.5 its earlier reasoning.
  Such a request is now tried once more on the same account a second later,
  and moves on only if that fails too.

## [1.0.21] — 2026-10-01 — A Codex account switch no longer kills a running turn

Windows installer: download `Switchy_1.0.21_x64-setup.exe` (or the `.msi`) below and run it. The installer isn't code-signed, so Windows SmartScreen asks you to confirm: choose More info, then Run anyway.

macOS (Apple Silicon): download `Switchy_1.0.21_aarch64.dmg` below, open it and drag Switchy into Applications. The app isn't signed, so macOS blocks the first launch: right-click Switchy in Applications and choose Open, or run `xattr -dr com.apple.quarantine /Applications/Switchy.app`.

### Fixed

- **A Codex window keeps working through an account switch.** When the proxy
  moved Codex to another account, Switchy handed the new account's login to
  every open Codex window at once. Codex cancels whatever a window has in
  flight when its login changes, so a window in the middle of a turn stopped
  with "Fatal error: application network permission was revoked", and several
  windows could fail at the same second. Switchy now waits until a window's
  conversations are all idle before handing it the new login. Its requests
  already go through the proxy on the new account in the meantime; only what
  `/status` shows catches up after the turn.

## [1.0.20] — 2026-09-30 — Claude account cards show the right usage after a switch

Windows installer: download `Switchy_1.0.20_x64-setup.exe` (or the `.msi`) below and run it. The installer isn't code-signed, so Windows SmartScreen asks you to confirm: choose More info, then Run anyway.

macOS (Apple Silicon): download `Switchy_1.0.20_aarch64.dmg` below, open it and drag Switchy into Applications. The app isn't signed, so macOS blocks the first launch: right-click Switchy in Applications and choose Open, or run `xattr -dr com.apple.quarantine /Applications/Switchy.app`.

### Fixed

- **Switching Claude accounts no longer shows the previous account's usage on
  the new one.** For up to a few minutes after a switch, the card of the
  account now in use showed the 5-hour and 7-day figures of the account just
  left. Usage figures are now kept per account.
- **Capturing a login from the edit dialog shows on the card straight away.**
  The card kept showing the provider name without the account's email or
  usage until the list reloaded, and saving the dialog afterwards could drop
  the capture just made.
- **The Official Claude card in use shows its account and usage again.** After
  the proxy handed Claude Code back, that card showed only "Claude Official"
  and Anthropic's web address, with no email and no 5-hour or 7-day figures,
  even with its login captured.

## [1.0.19] — 2026-09-30 — A network drop or turning the proxy off no longer strands open sessions

Windows installer: download `Switchy_1.0.19_x64-setup.exe` (or the `.msi`) below and run it. The installer isn't code-signed, so Windows SmartScreen asks you to confirm: choose More info, then Run anyway.

### Fixed

- **A network drop no longer locks out every subscription account.** When
  this machine lost its connection — switching Wi-Fi networks, say — each
  request failed on every Claude or Codex account in turn, and a few seconds
  of that opened every account's circuit breaker, so the proxy kept refusing
  for up to a minute and a half after the network was back. A dropped
  connection, a timeout or a refused exit check is now put down to the network
  rather than the account, unless that account goes out through a proxy of
  its own.
- **A signed-out account no longer turns a dropped connection into "Please run
  /login".** When every account failed, the app was shown the error of the
  last one tried; if that was an account whose login had been rejected, a
  lost connection or a rate limit came back as a 401 and Claude Code asked
  for a new sign-in instead of retrying. The app now sees what the accounts
  that were tried answered — a 502 it retries, or the rate limit — and the
  sign-in error only when no account got further.
- **Turning the proxy off no longer breaks open sessions.** Sessions started
  with the proxy on went on calling it after Switchy had handed the configs
  back and stopped listening. A running Claude Code session follows a
  changed API address in its `settings.json` but keeps the old one when the
  address is removed, so Switchy now names Anthropic's address when it hands
  back a config that had none, on Windows and in WSL; open Claude sessions
  move to it within seconds. A running Codex window keeps the address it
  started with whatever its config says, so the proxy's listener now stays up
  after the proxy is turned off and goes on serving those windows until the
  proxy is turned on again or Switchy quits. On quitting, Switchy hands the
  configs back first and keeps answering for a few seconds, so open Claude
  sessions move over before the port closes; open Codex windows lose the
  proxy and need a restart.

## [1.0.18] — 2026-09-23 — A picked account stays picked, `/status` shows it, and usage is counted per account

### Added

- **A new look.** Switchy no longer looks like cc-switch. A sidebar lists the
  apps, Usage Statistics and Settings, and inside Settings it lists the
  settings pages. Each account is one line with its email, whether it is in
  use, and its 5-hour and 7-day limits as small bars with the time to reset;
  a narrower limit, such as one model's, shows once it has been used. Enable
  and an edit button sit at the end of every line, the Claude account in use
  has *Capture login* in Enable's place, and pointing at a line shows a menu
  with duplicate, the switching order and delete. The window opens at
  1400×800, so full email addresses fit. Settings pages are plain sections
  instead of accordion cards. Backups and
  import/export are one page, *Switchy data*. The GitHub Copilot provider signs
  in from its own form, so Settings has no sign-in page. The type is IBM Plex,
  the accent is brass, and light and dark modes both follow it.

- **Usage Statistics is built around accounts.** A per-account table shows
  requests, tokens, success rate, rate-limit refusals and when each account
  was last used, over the range you pick. A Switches tab lists every account
  switch with its reason: picked by you, a failed request, a usage limit, a
  refused login, or rotation. When request logging is off, the page says so
  and can turn it on.
- **Signed-out accounts say so.** A card whose login was refused shows
  *Signed out* and how to sign in again, and a notice names the account when
  Switchy moves off it for that reason.

### Changed

- **Switchy is only about switching and pooling.** The MCP, prompt and skill
  managers, deep-link import, WebDAV sync, the updater, the session browser,
  the Claude plugin and onboarding toggles and partner promotion are gone.
  Providers, presets, universal providers, usage scripts, coding-plan quota,
  the speed test and session repair stay.
- **The Chinese interface is a full translation.** Labels read naturally in
  Chinese and Japanese, and the tray menu follows the app language.
- **Enable stays on every card with Switch automatically on.** Enabling an
  account puts it first in the switching order, so it answers from the next
  request, in open sessions too. Adding or removing an account from the
  switching order is in its line's menu.
- **The previous run's log is kept.** Switchy moves its log to
  `switchy.prev.log` when it starts instead of deleting it, and records what
  asked it to quit.

### Fixed

- **Switching never rewrites your settings.** For every tool, with the proxy
  on or off, in Windows and in WSL, a switch changes only what the provider
  owns: its endpoint, credentials and model. Hooks, plugins, MCP servers,
  trusted projects, permissions and everything else you or other tools set
  stay as they are. Before, a switch wrote back an old copy of the whole
  file that the provider card had kept, undoing changes made since, and
  copied the Windows Codex config into WSL's. The common config now reaches
  the tool when you save it.

- **An account you pick by hand stays picked.** With Switch automatically on,
  Enable (or the tray) now holds that account for 10 minutes: requests go
  only to it, with no failover or rotation, so if it is broken you see its
  error. After 10 minutes automatic switching takes over again. Before, the
  first failed request moved you to another account within seconds.

- **With the proxy on, `/status` shows the account you enabled.** Enabling a
  Claude account, or rotation moving to one, also switches Claude Code's
  saved login to it, as switching does with the proxy off. Codex's saved
  login, on Windows and in WSL, moves to an account you enable as soon as its
  login checks out, and to an account rotation moves to once it has answered
  a request, so new Codex sessions show it; a login OpenAI refuses is never
  given to Codex, which could not start on it. If the account you enable has
  a login OpenAI refuses, Codex is signed out the way `codex logout` does it,
  right then, so the next Codex you start opens on its own sign-in screen;
  sign in as that account. Turning the proxy off or restarting Switchy leaves
  Codex on the login it has.

- **`/status` in an open Codex window shows the account you switched to**
  (experimental, on by default: Settings → Pool → *Switch Codex's signed-in
  account*). Each Codex window started in WSL runs on its own Codex server,
  which Switchy signs in to the account in use, so `/status` shows the new
  account's email and limits as soon as you switch, without sending a
  message, and Orca still sees the window. Switchy adds a `codex` shell
  function to `~/.bashrc` for this; it applies to windows started from a new
  terminal. It relies on a Codex sign-in request OpenAI marks as unstable, so
  a Codex update can stop it; switching itself keeps working either way.

- **"Degraded" no longer appears on healthy accounts.** Only failures that
  are about the account count against it: a refused login, a server error, a
  timeout or a dropped connection. A request that is too long, or a rate limit
  that every account hits at once, no longer marks accounts as failing or
  takes them out of rotation.

- **The current card shows its own account's usage with the proxy on.** It
  showed the usage of the login the tool has saved, which the proxy does not
  use.

- **Usage badges stop showing "Query failed" when you switch often.** Each
  account's usage is fetched at most once a minute, and when the usage service
  refuses or the network fails, the last reading stays with its time. A card
  whose login has run out is renewed before its usage is read.

- **Switching accounts under the proxy reaches Claude Code and Codex in
  WSL.** Routing an app through the proxy now points its WSL install at the
  proxy too, so enabling another account, or rotation moving on, switches the
  sessions running there. Needs WSL's mirrored networking. WSL sessions
  started before this need a restart to pick it up.

- **Signing in to a Codex account works with the proxy on.** Enable the
  account's card and sign in, on Codex's sign-in screen or with
  `codex login`, on Windows or in WSL: the new login is stored with that
  card as soon as it appears, and the card shows the account signed in, with
  the failures the refused login left cleared. Before, a login made while
  the proxy served Codex was never picked up unless the account already had
  one.

- **Keeping Codex accounts warm works for ChatGPT logins.** It sent the Codex
  test model, an API model that a ChatGPT login refuses, so every warm-up of
  a ChatGPT-signed-in account failed. It now uses a model Codex itself offers
  to ChatGPT logins.

## [1.0.17] — 2026-09-23 — Works alongside Orca

Orca shows each Claude Code and Codex session in its sidebar through status
hooks it writes into their settings. Switchy writes the same files, and these
changes keep Orca's hooks, and so its sidebar, intact.

### Fixed

- **Turning the proxy off no longer undoes other tools' settings.** When the
  proxy hands Claude Code's `settings.json` or Codex's `config.toml` back —
  turned off, Switchy quit, or Switchy restarting after a crash — only what
  the proxy changed is put back. Hooks, plugins and settings another tool or
  you added while the proxy was on stay, Orca's status hooks among them.

- **Switching Claude accounts keeps your settings.** Switching between
  subscription accounts, with the proxy on or off, changes only the
  connection settings, in Windows and in WSL. Hooks (Orca's among them),
  plugins, permissions and the model stay as they are, even when an account
  card stored an older copy of them. A switch between two such cards used to
  remove Orca's hooks, and sessions started afterwards were missing from
  Orca's sidebar until the hooks were put back.

## [1.0.16] — 2026-09-22 — Settings has a Pool tab, and rotation counts the requested model's own limit

### Changed

- **The Proxy tab is now the Pool tab.** Its top card holds everything the
  account pool runs on, in the order each builds on the last: the local proxy,
  which apps are routed through it, *Switch automatically* per app, rotating
  accounts before the limit, and keeping accounts warm. Rotation and keep-warm
  are set once there instead of under each app's failover settings. The proxy
  server's address and statistics, the failover queues and circuit breaker,
  the rectifier and the outbound proxy are in collapsed sections below it.
- **Failover is now called Switch automatically**, and the failover queue is
  the **switching order**: an app with it on is served from that ordered list
  of providers rather than the one selected, moving down it when a request
  fails.

### Fixed

- **Rotation now sees a model's own weekly limit.** Fable has a 7-day limit
  of its own on top of the account's shared windows; Opus and Sonnet do not.
  Rotation only looked at the shared windows, so an account whose Fable
  allowance was used up still looked fresh and kept getting Fable requests
  until Anthropic refused one — and that refusal then benched the account
  for every model, Opus included. Now a request skips an account when the
  shared windows *or* the requested model's own window are at the
  threshold, and a refusal on a model's own window benches the account for
  that model only. Which window belongs to which model is learned from the
  answers themselves, so the first Fable request after Switchy starts sees
  only the shared windows.

## [1.0.15] — 2026-09-21 — Pooled accounts can be kept warm, and the proxy speaks English

### Added

- **Keep accounts warm** (Settings → Proxy → Auto Failover → Claude or Codex,
  off by default). A subscription's session window only opens when a real
  request is made, so an account nobody has used is cold when rotation
  reaches it — the whole window starts then, and nothing is known about its
  quota until a request has been spent finding out. With this on, each
  Official account whose window has lapsed is sent one single-token request,
  so it is already inside a window before it is needed. An account whose
  window is still running is skipped, and so is one at its limit, which keeps
  the cost near one request per account per window. Presenting the login
  renews it as well, but only as far as its refresh token reaches: that
  deadline comes from the last sign-in in the browser and renewing does not
  move it, so an account still needs `claude /login` or `codex login` when it
  passes. It runs while Switchy is running and needs neither the proxy nor
  rotation to be on. It is off by default because it spends quota with nobody
  present.

### Changed

- **What the proxy says is now in English.** Errors it returns to Claude Code
  and Codex, the messages behind failed takeovers and failed proxy starts,
  and the last-error line in the proxy status were the fork's Chinese
  strings — which is why turning the proxy on for a provider with no address
  configured answered `配置错误: Claude Provider 缺少 base_url 配置`.

## [1.0.14] — 2026-09-21 — The proxy returns the answer instead of dropping the connection

### Fixed

- **A request through the local proxy failing after the service had already
  answered.** Two faults, either of which broke the request on its way back:
  the proxy copied the upstream connection's framing headers onto a response
  whose body it had already read, which made it abort the client connection,
  and the first HTTPS call could panic because two TLS backends were linked
  with neither chosen. Claude Code saw a dropped connection, and once the
  proxy was switched off the same sessions kept calling the address it had
  been listening on.

## [1.0.13] — 2026-09-21 — One switch for Claude through the proxy

### Changed

- **Turning Local Proxy on for Claude is all it takes.** The separate
  *Serve Official Claude accounts through the proxy* switch is gone: an
  Official Claude account is served through the proxy whenever the proxy is
  on for Claude. The only case still refused is an Official account whose
  login has not been captured, and the message says to capture it first.

### Fixed

- **"Failed to toggle takeover" with no reason.** The message now carries
  the reason the takeover was refused.

## [1.0.12] — 2026-09-21 — Turning the proxy on for an Official Claude account can no longer break Claude Code

### Fixed

- **Claude Code answering `400` and then `Connection refused` after Local
  Proxy was turned on for Claude.** With an Official Claude account current
  and *Serve Official Claude accounts through the proxy* off, the proxy took
  Claude Code over anyway and had nothing to answer with. The takeover is now
  refused with a message naming the switch to turn on, and no file is touched.
- **The account-pool switches were greyed out until the proxy was running**,
  so the Claude switch could not be turned on before the takeover that needed
  it. They can now be set at any time.

Sessions that were started while the proxy was on keep calling it after it is
turned off; quit and reopen them.

## [1.0.11] — 2026-09-21 — Codex switches accounts in an open session; Claude and Codex can rotate accounts before the limit

A running Codex session reads its login once and refuses to reload another
account's, so switching Official Codex providers only ever took effect for
the next session. Routed through the local proxy, the open session follows
the switch. The same proxy can now carry Official Claude accounts, behind its
own switch, and both tools can move to the next account before the current
one is spent.

### Added

- **Codex account switching in an open session.** Turn the proxy on for
  Codex (Settings → Proxy → Local Proxy) and switching Official providers
  takes effect on the next message of a session that is already running.
  Codex keeps its own sign-in, its model list and its `codex resume`
  history; the proxy presents the selected account's login on each request.
  Sessions started before the proxy was turned on keep talking to OpenAI
  directly until they are restarted.
- **Rotate accounts before the limit** (Settings → Proxy → Auto Failover,
  Claude and Codex tabs; off by default). With automatic failover on, an
  Official account whose usage reaches the threshold — 98% unless you change
  it — is moved to the back of the queue until its limit resets, and an
  account the service refuses for usage is passed over until the reset it
  names. When every account is spent the request still goes out, so you see
  the service's own message.
- **Serve Official Claude accounts through the proxy** (Auto Failover →
  Claude; off by default). Claude Code stays signed in with its own
  subscription and only its API address changes; the proxy presents the
  selected Official account's captured login and keeps the account id in
  each request in step with it. Claude Code's own identity calls keep the
  login it sent. Without this switch an Official Claude provider is not
  served while the proxy is on, as before.
- **Exit check for stored logins.** Before a stored login is presented, the
  proxy asks the service's own edge where it sees this machine, over the
  route the request will take. If the answer is mainland China, or there is
  no answer, the request is held for up to 30 seconds and then refused;
  nothing is sent.
- **Stored logins stay usable while pooled.** A login whose access token is
  about to run out is renewed before it is presented, under the same
  newest-valid-login-wins rules as the two-installs reconciler, and the
  renewed login is handed back to the tool's own login file when that file
  holds the same account. A login the service has rejected is not retried;
  sign in again while that provider is current.

### Changed

- **Taking over Codex in ChatGPT mode** now redirects Codex's built-in
  provider instead of writing an API-key placeholder into `auth.json`, which
  had switched Codex to API-key mode against an address it never read.

## [1.0.10] — 2026-09-17 — Official Claude cards show their quota again

### Fixed

- **Every Official Claude card showing "Query failed" instead of its usage
  windows.** Anthropic's usage endpoint now refuses requests that don't
  identify themselves as Claude Code — any other `User-Agent`, or none, gets
  an HTTP 429 regardless of how often you ask. Switchy sent none, so the
  reading failed on every card, current or not, even with a freshly refreshed
  login. The quota request now carries the same `claude-code/<version>`
  identity Claude Code uses on that call. Nothing changed on your side; no
  re-login is needed. Codex and Gemini quota were unaffected.

## [1.0.9] — 2026-09-12 — Kimi Code joins the switcher; Official Codex accounts get the same care as Official Claude accounts

A Codex provider carries its whole `auth.json`, ChatGPT login included, so
switching Codex accounts never needed a separate capture step. What it lacked
was everything built around that login for Claude since 1.0.6. Those now apply
to Codex too. And a fifth CLI gets a tab.

### Added

- **Kimi Code CLI is a switchable app.** A Kimi provider is the whole of
  `~/.kimi-code/config.toml` (providers, models, `default_model`) plus the
  managed login in `credentials/kimi-code.json`. Switching writes both;
  switching away reads the refreshed login back into the provider you left,
  so a Kimi Code account you signed into stays with its provider the way a
  ChatGPT login stays with its Codex provider. Presets: Kimi Code (official,
  `kimi login` after the first switch), and OpenAI- or Anthropic-compatible
  API-key providers. MCP servers sync into `mcp.json`, skills into
  `~/.kimi-code/skills/`, `AGENTS.md` is the prompt file, sessions appear in
  the Session Manager, and the tray lists Kimi providers. Kimi's config
  directory can be overridden under Settings → Directories. Kimi has no usage or quota
  API, so its cards carry no usage badges.

- **Codex usage now shows every rate-limit window OpenAI reports**, including
  model-specific ones (for example the `Spark` lane's 5-hour and 7-day
  windows), as extra badges beside the account-wide window — the same row
  Claude's per-model lane already had.

- **Each Official Codex card shows which ChatGPT account it holds** — the
  email read from the login stored in the provider (hover it for the account
  id and plan) — and **its own usage figures**, not the current account's. A card
  with no login yet (a fresh preset you haven't run `codex login` on) shows
  neither.

- **A second Codex directory can be kept in step, such as WSL's `~/.codex`.**
  Set it under Settings → Directories (it is pre-filled from the default WSL
  distro on Windows, like the Claude one). Every switch writes the login there
  and merges the provider's `config.toml` fields over that machine's own file,
  leaving its `[mcp_servers]` and other per-machine keys alone. In the
  background the same reconciler that keeps the two Claude logins from racing
  each other's refresh token now does so for Codex, and leaves an install
  that is deliberately on an API key untouched.

### Changed

- **OpenClaw no longer has a tab by default.** It stays fully supported
  underneath; turn it back on under Settings → App visibility.

### Fixed

- **Codex usage never showed.** Current Codex releases no longer write
  `auth_mode` into `auth.json`; Switchy's reader treated the missing key as
  "no login" and hid the badges. A `tokens` block now counts as a ChatGPT
  login.

- **A Codex provider that had never been switched away from showed no
  account.** The login is only copied into the provider on switch-away, so a
  single-provider setup never got one. The current provider's card now reads
  the live login and files it into the provider at the same time.

- **Switching away could file one ChatGPT account's tokens under a different
  provider's saved login.** If you ran `codex login` as another account while a
  provider was current, the next switch stored that other account's tokens
  under it. Switchy now refuses that: the provider keeps the login it already
  holds, the tokens go to whichever Codex provider actually holds that account
  (if one does), and a message says what happened. It likewise refuses to
  save a login whose refresh token has been blanked, and refuses to let an
  older login overwrite a newer saved one — the same rules the Claude
  switch-away sync applies.

---

## [1.0.8] — 2026-08-16 — `/status` now reports the Claude account you actually switched to

### Fixed

- **Claude Code's `/status` stuck on one account no matter which one you
  switched to.** Switching wrote the account identity into a `.claude.json`
  sitting *inside* `~/.claude`, while Claude Code reads the `.claude.json`
  beside that directory. Machines with both files ended up with the login
  swapping correctly — requests really did run on the newly selected account —
  while the panel kept displaying the previous one indefinitely. Both the
  account swap and the MCP writer now resolve that file the same way Claude
  Code does, so they can no longer point at different files. On a WSL mirror the
  same rule now applies to the other side.

- **Plan, entitlement and usage figures left over from the previous account.**
  The identity block is only part of what Claude Code records per account: the
  usage utilization, subscription availability and model-access caches sit
  beside it. Only the identity was being swapped, so the account line could read
  correctly while everything around it described the account you had just left.
  Those fields now travel with the account, and a field the incoming account
  doesn't have is cleared rather than inherited. Machine-specific state stays
  with the machine — projects, MCP servers, onboarding, and the two identifiers
  that name the installation itself rather than the account signed into it.

  Accounts captured by earlier versions carry identity only — capture them once
  more to pick this up.

- **A switch could file one account's tokens under another account's saved
  login.** The switch-away sync identified the outgoing account by reading the
  identity file and assuming it matched the live tokens. Switchy now records
  which account it wrote the credentials for at the moment it writes them, and
  files them back by that record. It additionally refuses to save a login whose
  refresh token has been blanked, and refuses to let an older login overwrite a
  newer saved one — the same rules the Windows/WSL reconciler already applies.

- **Deep links reported "expected 'switchy' or legacy 'switchy'".** Leftover
  from the rename; the message now names the one scheme that exists.

---

## [1.0.7] — 2026-07-05 — Capturing and switching Official Claude accounts now works on macOS

### Fixed

- **"Capture current account" failing on macOS with "No Claude Code login
  found" even when logged in.** On macOS, Claude Code keeps its OAuth
  credentials in the login Keychain (`Claude Code-credentials`), not the
  `~/.claude/.credentials.json` file used on Windows and Linux. Capture read
  only the file, so it always reported no login; switching an Official account
  wrote a file Claude Code never reads, so the swap silently didn't take.
  Capture now reads the blob from the Keychain, and switching writes it back —
  updating the existing Keychain item in place when one is already there, so it
  overwrites the current login instead of leaving a duplicate. Windows and Linux
  are unchanged.

---

## [1.0.6] — 2026-06-13 — Credential mirror is now bidirectional, fixing recurring Windows 401s

### Fixed

- **Claude login on Windows expiring every few hours while Switchy is running.**
  The 1.0.5 credential-mirror was one-way (Windows → WSL): it kept feeding WSL a
  fresh token, so WSL's Claude Code could win the single-use refresh-token race
  and leave Windows holding a dead token (401 → re-login). When Windows then
  blanked its credentials on the failed refresh, the one-way copy propagated that
  blanked file to WSL too — taking down both sides. The mirror is now
  **bidirectional and health-aware**: it copies the freshest *valid* login to
  whichever side is stale, never propagates a blanked/dead file, and only syncs
  between the same account, so it cannot fight a manual account switch. It syncs
  only the Claude login block, leaving each machine's own MCP credentials intact.

---

## [1.0.5] — 2026-05-06 — Credential-mirror watcher keeps WSL Claude Code in sync after every refresh

### Added

- **Background credential-mirror watcher.** Switchy now watches
  `~/.claude/.credentials.json` for changes (atomic-write events from
  Claude Code's own OAuth refreshes) and copies the file to the configured
  mirror directory automatically. A one-shot startup copy catches up if the
  mirror is stale on app launch. Every mirror is logged under
  `[credential_mirror]` in `switchy.log`.

### Fixed

- **WSL Claude Code intermittently returning 401 hours after a switch.** The
  swap-time credential mirror correctly delivers tokens to both Windows and
  WSL, but Claude Code's OAuth refresh tokens are single-use and rotate
  server-side: whichever side refreshes first invalidates the other side's
  refresh token, leaving the loser unrecoverable. The watcher keeps WSL
  strictly downstream of Win's rotation chain, so WSL's Claude Code never
  has to attempt its own refresh against an already-burned token.

---

## [1.0.3] — 2026-05-02 — WSL mirror actually works, quota pollution fixed

### Added

- **WSL mirror auto-detection.** Switchy now auto-detects the default WSL
  distro and mirrors credentials there on every provider switch — no manual
  configuration required. The detected path is cached so the two `wsl.exe`
  probes only run once per app session.
- **Post-build installer copy.** `pnpm build` now copies the NSIS installer
  to the project root automatically.

### Fixed

- **WSL mirror never persisted.** The frontend auto-seed condition for the
  mirror directory was always false (`claudeMirrorDir === defaultClaudeMirrorDir`
  after the initial load set both to the same value). The backend now falls
  back to auto-detected WSL path regardless of whether the setting was saved.
- **`claude auth status` showed wrong account on WSL.** The credential mirror
  wrote `oauthAccount` to `~/.claude/.claude.json`, but Claude Code reads
  identity from `~/.claude.json` (home root). The mirror now updates both
  files.
- **Quota pollution on account switch.** Switching from account A to B showed
  A's cached quota on B's card. The live subscription query cache (5-minute
  staleTime) was never invalidated on switch. Now all subscription quota
  queries are invalidated when switching providers.
- **Refresh pill blocked by hover overlay.** Restored `relative z-20` on the
  quota pill container, lost during the flex-sibling refactor in `2965fd84`.
- **Hover overlay covering refresh pill** (commits `d2f365fc`–`2965fd84`).
  Four iterations moved the action strip from absolute-overlay to in-flow
  flex sibling.
- **Tray menu defaulting to Chinese** when system locale was English
  (`d2f365fc`).
- **Switch-away credential sync** (`08f19e2c`). Live credentials (potentially
  refreshed by Claude Code in the background) are now persisted back into the
  outgoing provider's snapshot before each switch, preventing token loss on
  multi-account rotation.

---

## [1.0.0] — 2026-04-18 — Switchy stands on its own

First release under the Switchy name. Cuts the project free from its upstream
fork lineage and ships native multi-account switching for Claude Code, plus
the installer/UX polish needed for a first-run-worthy build.

### Added

- **Native multi-account switching for "Official" Claude providers.** Each
  Official provider can be bound to a distinct Anthropic account via a
  one-click Capture. Switching between providers now swaps the full OAuth
  state in `~/.claude/`, mirrored to the configured WSL Claude target when
  applicable. Captured email is shown on the provider card; UUID is in the
  hover tooltip.
- **Per-account subscription quota on captured providers.** Provider cards
  bound to a captured account read quota from that account's credential
  snapshot instead of the live `~/.claude/` creds, so two Official cards no
  longer show the same number.
- **Tray left-click now surfaces the main window** (standard Windows tray
  behavior). Right-click still opens the menu.
- **NSIS installer hooks** that kill a running `switchy.exe` on uninstall
  and clean `EBWebView` / `$INSTDIR` so a fresh install doesn't inherit the
  old webview cache. Install-time kept non-destructive — the "app is
  running" prompt during upgrade is preserved.

### Changed

- **Project namespace** is now Switchy throughout: bundle id, binary name,
  Rust crate, Cargo + `package.json` metadata, GitHub repo, deep-link
  scheme (`switchy://`). Legacy `ccswitch://` links continue to resolve.
- **App data directory** is now `~/.switchy/` (was `~/.cc-switch/`) and the
  database file is `switchy.db`. First launch of this build runs a one-shot
  migration shim that renames the old directory in place — existing
  providers, skills, and WebDAV state carry over untouched.
- **Version line reset to 1.0.0.** Prior 3.x entries below describe upstream
  CC Switch releases that Switchy inherited via fork — preserved verbatim as
  history, not as Switchy's own release line.

### Fixed

- Auth Center settings panel now renders in English when the locale is
  English (10 missing `t()` keys added across EN/ZH/JA locales).
- `ProviderForm.tsx` capture-save race that was clobbering
  `capturedClaudeAccount` in the DB when the form was saved after a fresh
  Capture (stale `initialData` shallow-spread).

---

## Pre-Switchy history (upstream CC Switch)

Entries below predate the April 2026 Switchy rename and describe upstream
CC Switch releases — preserved verbatim as history.

## [3.12.3] - 2026-03-24

Major release adding GitHub Copilot reverse proxy support, macOS code signing & Apple notarization, intelligent reasoning effort mapping for o-series models, skill backup/restore lifecycle, proxy gzip compression, and critical fixes for WebDAV password safety, tool message parsing, and dark mode.

**Stats**: 36 commits | 107 files changed | +9,124 insertions | -802 deletions

### Added

- **GitHub Copilot Reverse Proxy**: Full GitHub Copilot integration as a Claude Code provider via OAuth Device Code flow; includes multi-account management, automatic token refresh, Anthropic ↔ OpenAI format conversion, real-time model list fetching, and usage statistics (#930)
- **Copilot Auth Center**: New Auth Center panel in Settings for managing GitHub accounts globally, with per-provider account binding via `meta.authBinding`
- **Tool Search Toggle**: Added `ENABLE_TOOL_SEARCH` env var support for Claude 2.1.76+; exposed as a checkbox in the provider Common Config editor (#930)
- **Reasoning Effort Mapping**: Two-tier `resolve_reasoning_effort()` for OpenAI o-series and GPT-5+ models — explicit `output_config.effort` takes priority, falling back to thinking `budget_tokens` thresholds (<4 000→low, 4 000–16 000→medium, ≥16 000→high); covers both Chat Completions and Responses API paths with 17 unit tests
- **OpenCode SQLite Backend**: Added SQLite session storage support for OpenCode alongside existing JSON backend; dual-backend scan with SQLite priority on ID conflicts, atomic session deletion, and path validation (#1401)
- **Skill Auto-Backup**: Skill files are automatically backed up to `~/.cc-switch/skill-backups/` before uninstall, with metadata preserved in `meta.json`; old backups pruned to keep at most 20
- **Skill Backup Restore & Delete**: Added list/restore/delete commands for skill backups; restore copies files back to SSOT, saves the DB record, and syncs to the current app with rollback on failure
- **macOS Code Signing & Notarization**: CI now imports an Apple Developer ID certificate, signs the universal binary, submits for Apple notarization, and staples the ticket to both `.app` and `.dmg`; a hard-fail verification step (`codesign --verify` + `spctl -a` + `stapler validate`) gates the release for both artifacts
- **Codex 1M Context Window Toggle**: One-click checkbox in Codex config editor to set `model_context_window = 1000000` with auto-populated `model_auto_compact_token_limit = 900000`; unchecking removes both fields
- **Disable Auto-Upgrade Toggle**: Added `DISABLE_AUTOUPDATER` env var checkbox in the Claude Common Config editor to prevent Claude Code from auto-upgrading

### Changed

- **Skills Cache Strategy**: Replaced `invalidateQueries` with direct `setQueryData` updates for skill install/uninstall/import operations; added `staleTime: Infinity` with `keepPreviousData` to eliminate loading flicker (#1573)
- **Proxy Gzip Compression**: Non-streaming proxy requests now auto-negotiate gzip compression instead of forcing `identity`; streaming requests conservatively keep `identity` to avoid SSE decompression errors
- **o1/o3 Model Compatibility**: Chat Completions proxy forwarding now correctly uses `max_completion_tokens` instead of `max_tokens` for OpenAI o-series models such as o1/o3/o4-mini (#1451)
- **OpenCode Model Variants**: Placed OpenCode model variants at top level instead of inside options for better discoverability (#1317)
- **Skills Import Flow**: Replaced implicit filesystem-based app inference with explicit `ImportSkillSelection` to prevent incorrect multi-app activation; added reconciliation to remove disabled/orphaned symlinks and MCP servers from live config
- **Claude 4.6 Context Window**: Updated Claude Opus 4.6 and Sonnet 4.6 context window from 200K to 1M across OpenClaw and OpenCode presets (GA release)
- **MiniMax Model Upgrade**: Updated MiniMax presets from M2.5 to M2.7 across Claude, OpenClaw, and OpenCode configurations with updated partner descriptions in all three locales
- **Xiaomi MiMo Model Upgrade**: Updated MiMo presets from mimo-v2-flash to mimo-v2-pro across all supported applications
- **AddProviderDialog Simplification**: Removed redundant OAuth tab, reducing dialog from 3 tabs to 2 (app-specific + universal)
- **Provider Form Advanced Options Collapse**: Model mapping, API format, and other advanced fields in the Claude provider form now auto-collapse when empty; auto-expands when any value is set or when a preset fills them in

### Fixed

- **WebDAV Password Silent Clear**: Fixed WebDAV password being silently wiped when ProviderList or UsageScriptModal saved settings by stripping `webdavSync` from frontend payloads and adding backend backfill logic in `merge_settings_for_save()` to preserve existing passwords
- **Tool Message Parsing**: Fixed tool_use/tool_result message classification across Claude (tool_result content blocks), Codex (function_call/function_call_output payloads), and Gemini (array content + toolCalls extraction) session providers (#1401)
- **Dark Mode Selector**: Changed Tailwind `darkMode` from `["selector", "class"]` to `["selector", ".dark"]` to ensure correct dark mode activation (#1596)
- **Copilot Request Fingerprint**: Unified Copilot request fingerprint headers across all API call sites to prevent User-Agent leakage and stream check mismatches
- **o-series Responses API Tokens**: Kept Responses API on the correct `max_output_tokens` field for o-series models instead of incorrectly injecting `max_completion_tokens`
- **Provider Form Double Submit**: Prevented duplicate submissions on rapid button clicks in provider add/edit forms (#1352)
- **Ghostty Session Restore**: Fixed Claude session restore in Ghostty terminal (#1506)
- **Skill ZIP Import Extension**: Added `.skill` file extension support in ZIP import dialog (#1240, #1455)
- **Skill ZIP Install Target App**: ZIP skill installs now use the currently active app instead of always defaulting to Claude
- **OpenClaw Active Card Highlight**: Fixed active OpenClaw provider card not being highlighted (#1419)
- **Responsive Layout with TOC**: Improved responsive design when TOC title exists (#1491)
- **Import Skills Dialog White Screen**: Added missing TooltipProvider in ImportSkillsDialog to prevent runtime crash when opening the dialog
- **Panel Bottom Blank Area**: Replaced hardcoded `h-[calc(100vh-8rem)]` with `flex-1 min-h-0` across all content panels to eliminate bottom gap caused by mismatched offset values

### Docs

- **Pricing Model ID Normalization**: Added documentation section explaining model ID normalization rules (prefix stripping, suffix trimming, `@`→`-` replacement) in EN/ZH/JA user manuals (#1591)
- **macOS Signed & Notarized**: Removed all `xattr` workaround instructions and "unidentified developer" warnings from README, README_ZH, installation guides (EN/ZH/JA), and FAQ pages (EN/ZH/JA); replaced with "signed and notarized by Apple" messaging

---

## [3.12.2] - 2026-03-12

Post-v3.12.1 work focuses on Common Config safety during proxy takeover and more reliable Codex TOML editing.

**Stats**: 5 commits | 22 files changed | +1,716 insertions | -288 deletions

### Added

- **Empty State Guidance**: Improved first-run experience with detailed import instructions and a conditional Common Config snippet hint for Claude/Codex/Gemini providers

### Changed

- **Proxy Takeover Restore Flow**: Proxy takeover hot-switch and provider sync now refresh the restore backup instead of overwriting live config files, rebuilding effective provider settings with Common Config applied so rollback preserves the real user configuration
- **Codex TOML Editing Engine**: Refactored Codex `config.toml` updates onto shared section-aware TOML helpers in Rust and TypeScript, covering `base_url` and `model` field edits across provider forms and takeover cleanup
- **Common Config Initialization Lifecycle**: Startup now auto-extracts Common Config snippets from clean live configs before takeover restoration, tracks explicit "snippet cleared" state, and persists a one-time legacy migration flag to avoid repeated backfills

### Fixed

- **Common Config Loss During Takeover**: Fixed cases where proxy takeover could drop Common Config changes, overwrite live configs during sync, or produce incomplete restore snapshots when switching providers
- **Codex Restore Snapshot Preservation**: Fixed Codex takeover restore backups so existing `mcp_servers` blocks survive provider hot-switches instead of being discarded; changed MCP backup preservation from wholesale table replacement to per-server-id merge so provider/common-config MCP updates win on conflict while live-only servers are retained
- **Cleared Snippet Resurrection**: Fixed startup auto-extraction recreating Common Config snippets that users had intentionally cleared
- **Codex `base_url` Misplacement**: Fixed Codex `base_url` extraction and editing to target the active `[model_providers.<name>]` section instead of appending to the file tail or confusing `mcp_servers.*.base_url` entries for provider endpoints

---

## [3.12.1] - 2026-03-12

### Patch Release

Stability-focused patch release fixing the Common Config modal infinite reopen loop, a WebDAV sync foreign key constraint failure, several i18n interpolation issues, and a Windows toolbar compact mode bug. Also adds **StepFun** provider presets, **OpenClaw input type selection** and **authHeader** support, upgrades Gemini to **3.1-pro**, and welcomes four new sponsor partners.

**Stats**: 19 commits | 56 files changed | +1,429 insertions | -396 deletions

### Added

#### Provider Presets

- **StepFun**: Added StepFun (阶跃星辰) provider presets including the step-3.5-flash model across supported applications (#1369, thanks @hengm3467)

#### OpenClaw Enhancements

- **Input Type Selection**: Added input type selection dropdown for model Advanced Options in OpenClaw configuration form (#1368, thanks @liuxxxu)
- **authHeader Field**: Added optional `authHeader` boolean to OpenClawProviderConfig for vendor-specific auth header support (e.g. Longcat), and refactored form state to reuse the shared type

#### Sponsor Partners

- **Micu API**: Added Micu API as sponsor partner with affiliate links
- **XCodeAPI**: Added XCodeAPI as sponsor partner
- **SiliconFlow**: Added SiliconFlow (硅基流动) as sponsor partner with affiliate links
- **CTok**: Added CTok as sponsor partner

### Changed

- **UCloud → Compshare**: Renamed UCloud provider to Compshare (优云智算) with full i18n support across all three locales (EN/ZH/JA)
- **Compshare Links**: Updated Compshare sponsor registration links to coding-plan page
- **Gemini Model Upgrade**: Upgraded default Gemini model from 2.5-pro to 3.1-pro in provider presets

### Fixed

#### Common Config & UI

- **Common Config Modal Loop**: Fixed an infinite reopen loop in the Common Config modal and added draft editing support to prevent data loss during edits
- **Toolbar Compact Mode (Windows)**: Fixed toolbar compact mode not triggering on Windows due to left-side overflow (#1375, thanks @zuoliangyu)
- **Session Search Index**: Fixed session search index not syncing with query data, causing stale list display after session deletion

#### Sync & Data

- **WebDAV Provider Health FK**: Fixed foreign key constraint failure when restoring `provider_health` table during WebDAV sync

#### Provider & Preset

- **Longcat authHeader**: Added missing `authHeader: true` to Longcat provider preset (#1377, thanks @wavever)
- **OpenClaw Tool Permissions**: Aligned OpenClaw tool permission profiles with upstream schema (#1355, thanks @bigsongeth)
- **X-Code API URL**: Corrected X-Code API URL from `www.x-code.cn` to `x-code.cc`

#### i18n & Localization

- **Stream Check Toast**: Fixed stream check toast i18n interpolation keys not matching translation placeholders
- **Proxy Startup Toast**: Fixed proxy startup toast not interpolating address and port values (#1399, thanks @Mason-mengze)
- **OpenCode API Format Label**: Renamed OpenCode API format label from "OpenAI" to "OpenAI Responses" for accuracy

---

## [3.12.0] - 2026-03-09

### Feature Release

This release restores the **Model Health Check (Stream Check)** UI, adds **OpenAI Responses API** format conversion, introduces the **Bedrock Optimizer** for thinking + cache injection, expands provider presets (Ucloud, Micu, X-Code API, Novita, Bailian For Coding), overhauls **OpenClaw config panels** with a JSON5 round-trip write engine, enhances **WebDAV sync** with dual-layer versioning, and delivers a comprehensive **i18n audit** fixing 69 missing keys alongside 20+ bug fixes.

**Stats**: 56 commits | 221 files changed | +20,582 insertions | -8,026 deletions

### Added

#### Stream Check (Model Health Check)

- **Restore Stream Check UI**: Brought back the model health check (Stream Check) panel for testing provider endpoint availability with live streaming validation
- **First-Run Confirmation**: Added a confirmation dialog on first use of Stream Check to inform users about the feature's purpose and network requests
- **OpenAI Chat Format Support**: Stream Check now supports `openai_chat` api_format, enabling health checks for providers using OpenAI-compatible endpoints

#### OpenAI Responses API

- **Responses API Format Conversion**: New `api_format = "openai_responses"` option enabling Anthropic Messages ↔ OpenAI Responses API bidirectional conversion for providers that implement the Responses API
- **Responses API Deduplication**: Deduplicated and improved the Responses API conversion logic, consolidating shared transformation code

#### Bedrock Optimizer

- **Bedrock Request Optimizer**: PRE-SEND optimizer that injects thinking parameters and cache control blocks into AWS Bedrock requests, enabling extended thinking and prompt caching on Bedrock endpoints (#1301)

#### OpenClaw Enhancements

- **JSON5 Round-Trip Write Engine**: Overhauled OpenClaw config panels with a JSON5 round-trip write engine that preserves comments, formatting, and ordering when saving configuration changes
- **Config Panel Improvements**: Redesigned EnvPanel as a full JSON editor, added `tools.profile` selection to ToolsPanel, introduced OpenClawHealthBanner for config validation warnings, and added legacy timeout migration support in Agents Defaults
- **Agent Model Dropdown**: Replaced text inputs with dropdown selects for OpenClaw agent model configuration, offering a curated list of available models
- **User-Agent Toggle**: Added a User-Agent header toggle for OpenClaw, defaulting to off to avoid potential compatibility issues with certain providers

#### Provider Presets

- **Ucloud**: Added Ucloud partner provider preset for Claude, Codex, and OpenClaw with endpointCandidates, unified apiKeyUrl, refreshed model defaults, and OpenClaw `templateValues` / `suggestedDefaults`
- **Micu**: Added Micu partner provider preset for Claude, Codex, OpenClaw, and OpenCode with OpenClaw `templateValues` / `suggestedDefaults`
- **X-Code API**: Added X-Code API partner provider preset for Claude, Codex, and OpenCode with endpointCandidates
- **Novita**: Added Novita provider presets and icon across all supported apps (#1192)
- **Bailian For Coding**: Added Bailian For Coding preset configuration (#1263)
- **SiliconFlow Partner Badge**: Added partner badge designation for SiliconFlow provider presets
- **Model Role Badges**: Added model role badges (e.g., Opus, Sonnet) to provider presets and reordered presets to prioritize Opus models

#### WebDAV Sync

- **Dual-Layer Versioning**: Added protocol v2 + db-v6 dual-layer versioning to WebDAV sync, enabling backward-compatible sync format evolution and automatic migration detection
- **Auto-Sync Confirmation**: Added a confirmation dialog when toggling WebDAV auto-sync on/off to prevent accidental changes

#### Usage & Data

- **Daily Rollups & Auto-Vacuum**: Added usage daily rollups for aggregated statistics, incremental auto-vacuum for storage management, and sync-aware backup that coordinates with WebDAV sync cycles
- **UsageFooter Extra Fields**: Added extra field display in UsageFooter component for normal mode, showing additional usage metadata (#1137)

#### Session Management

- **Session Deletion**: Added session deletion with per-provider cleanup and path safety validation, allowing users to remove individual conversation sessions

#### UI & Config

- **Auth Field Selector**: Restored Claude provider auth field selector supporting both AUTH_TOKEN and API_KEY authentication modes
- **Failover Toggle**: Moved failover toggle to display independently on the main page with a confirmation dialog for enabling/disabling
- **Common Config Auto-Extract**: Auto-extract Common Config Snippets from live configuration files on first run, seeding initial common config without manual setup
- **New Provider Page Improvements**: Improved the new provider page with API endpoint and model name fields (#1155)

### Changed

#### Architecture

- **Common Config Runtime Overlay**: Common Config is now applied as a runtime overlay during provider switching instead of being materialized (merged) into each provider's stored config. This preserves the original provider config in the database and applies common settings dynamically at write time
- **First-Run Auto-Extract**: On first run, Common Config Snippets are automatically extracted from the current live configuration files, eliminating the need for manual initial setup

### Fixed

#### Proxy & Streaming

- **OpenAI Streaming Conversion**: Fixed OpenAI ChatCompletion → Anthropic Messages streaming conversion that could produce malformed events under certain response structures
- **Codex /responses/compact Route**: Added support for Codex `/responses/compact` route in proxy forwarding (#1194)
- **Codex Common Config TOML Merge**: Fixed Codex Common Config to use structural TOML merge/subset instead of raw string comparison, correctly handling key ordering and formatting differences
- **Proxy Forwarder Failure Logs**: Improved proxy forwarder failure logging with more descriptive error messages

#### Provider & Preset

- **X-Code Rename**: Renamed "X-Code" provider to "X-Code API" for consistency with the official branding
- **SSSAiCode Missing /v1**: Added missing `/v1` path to SSSAiCode default endpoint for Codex and OpenCode
- **AICoding URL Fix**: Removed `www` prefix from aicoding.sh provider URLs to match the correct domain
- **New Provider Page Input Handling**: Fixed the new provider page so API endpoint / model fields handle line-break deletion correctly and added the missing `codexConfig.modelNameHint` i18n key for zh/en/ja

#### Platform

- **Cache Hit Token Statistics**: Fixed missing token statistics for cache hits in streaming responses (#1244)
- **Minimize-to-Tray Auto Exit**: Fixed issue where the application would automatically exit after being minimized to the system tray for a period of time (#1245)

#### i18n & Localization

- **Comprehensive i18n Audit**: Added 69 missing i18n keys and fixed hardcoded Chinese strings across the application, improving localization coverage for all three languages (zh/en/ja)
- **Model Test Panel i18n**: Corrected i18n key paths for model test panel title and description
- **JSON5 Slash Escaping**: Normalized JSON5 slash escaping and added i18n support for OpenClaw panel labels

#### UI

- **Skills Count Display**: Fixed skills count not displaying correctly when adding new skills (#1295)
- **Endpoint Speed Test**: Removed HTTP status code display from endpoint speed test results to reduce visual noise
- **Outline Button Text Tone**: Aligned outline button text color tone with usage refresh control for visual consistency (#1222)

### Performance

- **OpenClaw Config Write Skip**: Skip backup and atomic write when OpenClaw configuration content is unchanged, avoiding unnecessary I/O operations

### Documentation

- **User Manual i18n**: Restructured user manual for internationalization and added complete EN/JA translations alongside the existing ZH documentation
- **User Manual OpenClaw**: Added OpenClaw coverage and completed settings documentation for the user manual
- **UCloud CompShare Sponsor**: Added UCloud CompShare as a sponsor partner
- **Docs Directory Reorganization**: Reorganized docs directory structure, added user manual links to all three README files, removed cross-language links from user manual sections, and synced README features across EN/ZH/JA

### Maintenance

- **Periodic Maintenance Timer**: Consolidated periodic maintenance timers into a unified scheduler, combining vacuum and rollup operations into a single timer
- **OpenClaw Save Toast**: Removed backup path display from OpenClaw save toasts for cleaner notification messages

---

## [3.11.1] - 2026-02-28

### Hotfix Release

This release reverts the Partial Key-Field Merging architecture introduced in v3.11.0, restoring the proven "full config overwrite + Common Config Snippet" mechanism, and fixes several UI and platform compatibility issues.

**Stats**: 8 commits | 52 files changed | +3,948 insertions | -1,411 deletions

### Reverted

- **Restore Full Config Overwrite + Common Config Snippet** (revert 992dda5c): Reverted the partial key-field merging refactoring from v3.11.0 due to critical issues — non-whitelisted custom fields were lost during provider switching, backfill permanently stripped non-key fields from the database, and the whitelist required constant maintenance. Restores full config snapshot write, Common Config Snippet UI and backend commands, and 6 frontend components/hooks

### Changed

- **Proxy Panel Layout**: Moved proxy on/off toggle from accordion header into panel content area, placed directly above app takeover options, ensuring users see takeover configuration immediately after enabling the proxy
- **Manual Import for OpenCode/OpenClaw**: Removed auto-import on startup; empty state now shows an "Import Current Config" button, consistent with Claude/Codex/Gemini behavior

### Fixed

- **"Follow System" Theme Not Auto-Updating**: Delegated to Tauri's native theme tracking (`set_window_theme(None)`) so the WebView's `prefers-color-scheme` media query stays in sync with OS theme changes
- **Compact Mode Cannot Exit**: Restored `flex-1` on `toolbarRef` so `useAutoCompact`'s exit condition triggers correctly based on available width instead of content width
- **Proxy Takeover Toast Shows {{app}}**: Added missing `app` interpolation parameter to i18next `t()` calls for proxy takeover enabled/disabled messages
- **Windows Protocol Handler Side Effects**: Disabled environment check and one-click install on Windows to prevent unintended protocol handler registration

---

## [3.11.0] - 2026-02-26

### Feature Release

This release introduces **OpenClaw** as the fifth supported application, a full **Session Manager** for browsing conversation history across all apps, an independent **Backup Management** panel, **Oh My OpenCode (OMO)** integration, and 50+ other features, fixes, and improvements across 147 commits.

**Stats**: 147 commits | 274 files changed | +32,179 insertions | -5,467 deletions

### Added

#### OpenClaw Support (New Application)

- **OpenClaw Integration**: Full management support for OpenClaw as the fifth application in CC Switch, including provider switching, configuration panels (Env / Tools / Agents Defaults), Workspace file management (HEARTBEAT / BOOTSTRAP / BOOT), daily memory files, and additive overlay mode
- **OpenClaw Provider Presets**: 13+ built-in provider presets with brand icon and complete i18n (zh/en/ja)
- **OpenClaw Form Fields**: Dedicated provider form with providerKey input, model allowlist auto-registration, and default model button
- **OpenClaw Config Panels**: Env editor, Tools editor, and Agents Defaults editor backed by JSON5 read/write (`openclaw_config.rs`)

#### Session Manager

- **Session Manager**: Browse and search conversation history for Claude Code, Codex, Gemini CLI, OpenCode, and OpenClaw with table-of-contents navigation and in-session search
- **Session App Filter**: Auto-filter sessions by current app when entering the session page
- **Session Performance**: Parallel directory scanning and head-tail JSONL reading for faster session list loading

#### Backup Management

- **Backup Panel**: Independent backup management panel with configurable backup policy (max count, auto-cleanup) and backup rename support
- **Periodic Backup**: Hourly automatic backup timer during runtime
- **Pre-Migration Backup**: Automatic backup before database schema migrations with backfill warning
- **Delete Backup**: Delete individual backup files with confirmation dialog
- **Backup Time Fix**: Use local time instead of UTC for backup file names

#### Oh My OpenCode (OMO)

- **OMO Integration**: Full Oh My OpenCode config file management with agent model selection, category configuration, and recommended model fill
- **OMO Slim**: Lightweight oh-my-opencode-slim mode support with OmoVariant parameterization
- **OMO Cross-Exclusion**: Enforce OMO ↔ OMO Slim mutual exclusion at the database level

#### Workspace

- **Daily Memory Search**: Full-text search across daily memory files with date-sorted display
- **Clickable Paths**: Directory paths in workspace panels are now clickable; renamed “Today's Note” to “Add Memory”
- **Workspace Files Panel**: Manage bootstrap markdown files for OpenClaw (HEARTBEAT / BOOTSTRAP / BOOT types)

#### Provider Presets

- **AWS Bedrock**: Support for AKSK and API Key authentication modes (Claude and OpenCode)
- **SSAI Code**: Partner provider preset across all five apps
- **CrazyRouter**: Partner provider preset with custom icon
- **AICoding**: Partner provider preset with i18n promotion text
- **Bailian**: Renamed from Qwen Coder with new icon; updated domestic model providers to latest versions

#### Proxy & Network

- **Thinking Budget Rectifier**: New rectifier for thinking budget parameters with dedicated module (`thinking_budget_rectifier.rs`)
- **WebDAV Auto Sync**: Automatic periodic sync with large file protection mechanism

#### UI & UX

- **Theme Animation**: Circular reveal animation when toggling between light and dark themes
- **Claude Quick Toggles**: Quick toggle switches in the Claude config JSON editor for common settings
- **Dynamic Endpoint Hint**: Context-aware hint text in endpoint input based on API format selection
- **AppSwitcher Auto Compact**: Automatically collapse to compact mode based on available width, with smooth transition animation
- **App Transition**: Fade-in/fade-out animation when switching between OpenClaw and other apps
- **Silent Startup Conditional**: Show silent startup option only when launch-on-startup is enabled

#### Settings & Environment

- **First-Run Confirmation**: Confirmation dialogs for proxy and usage features on first use
- **Local Proxy Toggle**: `enableLocalProxy` setting to control proxy UI visibility on the home page
- **Environment Check**: More granular local environment detection (installed CLI tool versions, Volta path detection)

#### Usage & Pricing

- **Usage Dashboard Enhancement**: Auto-refresh control, robust formatting, and request log table improvements
- **New Model Pricing**: Added pricing data for claude-opus-4-6 and gpt-5.3-codex with incremental data seeding

### Changed

#### Architecture

- **Partial Key-Field Merging (⚠️ Breaking, reverted in v3.11.1)**: Provider switching now uses partial key-field merging instead of full config overwrite, preserving user's non-provider settings (plugins, MCP, permissions). The "Common Config Snippet" feature has been removed as it is no longer needed. Removes 6 frontend files and ~150 lines of backend dead code (#1098)
- **Manual Import**: Replaced auto-import on startup with manual “Import Current Config” button in empty state, reducing ~47 lines of startup code
- **OMO Variant Parameterization**: Eliminated ~250 lines of OMO/OMO Slim code duplication via `OmoVariant` struct with STANDARD/SLIM constants
- **OMO Common Config Removal**: Removed the two-layer merge system for OMO common config (-1,733 lines across 21 files)

#### Code Quality

- **ProviderForm Decomposition**: Extracted ProviderForm.tsx from 2,227 lines to 1,526 lines by splitting into 5 focused modules (opencodeFormUtils, useOmoModelSource, useOpencodeFormState, useOmoDraftState, useOpenclawFormState)
- **Shared MCP/Skills Components**: Extracted AppCountBar, AppToggleGroup, and ListItemRow shared components to eliminate duplication across MCP and Skills panels
- **OpenClaw TanStack Query Migration**: Migrated Env, Tools, and AgentsDefaults panels from manual useState/useEffect to centralized TanStack Query hooks

#### Settings Layout

- **Proxy Tab**: Split Advanced tab into dedicated Proxy tab (local proxy, failover, rectifiers, global outbound proxy); moved pricing config to Usage dashboard as collapsible accordion. SettingsPage reduced from ~716 to ~426 lines with 5-tab layout: General | Proxy | Advanced | Usage | About
- **Data Section Split**: Split data accordion into Import/Export and Cloud Sync sections for better discoverability

#### Terminal & Config

- **Unified Terminal Selection**: Consolidated terminal preference to global settings; added WezTerm support and terminal name mapping (iterm2 → iterm)
- **OpenClaw Agents Panel**: Primary model field set to read-only; detailed model fields (context window, max tokens, reasoning, cost) moved to advanced options
- **Claude Model Update**: Updated Claude model references from 4.5 to 4.6 across all provider presets

### Fixed

#### Critical

- **Windows Home Dir Regression**: Restored default home directory resolution on Windows to prevent providers/settings “disappearing” when `HOME` env var differs from the real user profile directory (Git/MSYS environments); auto-detects v3.10.3 legacy database location
- **Linux White Screen**: Disabled WebKitGTK hardware acceleration on AMD GPUs (Cezanne/Radeon Vega) to prevent EGL initialization failure causing blank screen on startup
- **OpenAI Beta Parameter**: Stopped appending `?beta=true` to OpenAI Chat Completions endpoints, fixing request failures for Nvidia and other `apiFormat=”openai_chat”` providers
- **Health Check Auth Mode**: Health check now respects provider's auth_mode setting instead of always using x-api-key header

#### Provider & Preset

- **OpenClaw /v1 Prefix**: Removed /v1 prefix from OpenClaw anthropic-messages presets to prevent double path (/v1/v1/messages) with Anthropic SDK auto-append
- **Opus Pricing**: Corrected Opus pricing from $15/$75 to $5/$25 and upgraded model ID to claude-opus-4-6
- **AIGoCode URLs**: Unified API base URL to https://api.aigocode.com across all apps; removed trailing /v1 suffix
- **Zhipu GLM**: Removed outdated partner status from Claude, OpenCode, and OpenClaw presets
- **API Key Visibility**: Restored API Key input field when creating new Claude providers (was incorrectly hidden for non-cloud_provider categories)

#### OMO / OMO Slim

- **OMO Slim Category Checks**: Added missing omo-slim category checks across add/form/mutation paths
- **OMO Slim Cache Invalidation**: Invalidate OMO Slim query cache after provider mutations to prevent stale UI state
- **OMO Recommended Models**: Synced agent/category recommended models with upstream sources; fixed provider/model format to pure model IDs
- **OMO Fill Feedback**: Added toast feedback when “Fill Recommended” button silently fails
- **OMO Last-Provider Restriction**: Removed last-provider deletion restriction for OMO/OMO Slim plugins
- **OpenCode Model Validation**: Reject saving OpenCode providers without at least one configured model

#### OpenClaw

- **OpenClaw P0-P3 Fixes**: Fixed 25 missing i18n keys, replaced key={index} with stable crypto.randomUUID(), excluded openclaw from ProxyToggle/FailoverToggle, added deep link merge_additive_config(), unified serde(flatten) naming, added directory existence checks, removed dead code, added duplicate key validation
- **OpenClaw Robustness**: Fixed EnvPanel visibleKeys using entry key names instead of array indices; added NaN guards; validated provider ID and model before import
- **OpenClaw i18n Dedup**: Merged duplicate openclaw i18n keys to restore provider form translations

#### Platform

- **Window Flash**: Prevented window flicker on silent startup (Windows)
- **Title Bar Theme**: Title bar now follows dark/light mode theme changes
- **Skills Path Separator**: Fixed path separator matching for skill installation status on Windows (supports both `/` and `\`)
- **WSL Conditional Compilation**: Added `#[cfg(target_os = “windows”)]` to WSL helper functions to eliminate dead_code warnings on non-Windows platforms

#### UI

- **Toolbar Clipping**: Removed toolbar height limit that was clipping AppSwitcher
- **Update Badge**: Show update badge instead of green check when a newer version is available
- **Session Button Visibility**: Only show Session Manager button for Claude and Codex apps
- **Directory Spacing**: Added vertical spacing between directory setting sections
- **Dark Mode Cards**: Unified SQL import/export card styling in dark mode
- **OpenClaw Scroll**: Enabled scrolling for OpenClaw configuration panel content

#### i18n & Localization

- **Session Manager i18n**: Replaced hardcoded Chinese strings with i18n keys for relative time, role labels, and UI elements
- **OpenClaw Default Model Label**: Renamed “Enable/Default” to “Set as Default / Current Default” with wider button
- **Daily Memory Sort**: Sort daily memory files by filename date (YYYY-MM-DD.md) instead of modification time
- **Backup Name i18n**: Use local time for backup file names

#### Other

- **Skill Doc URL**: Use actual branch from download_repo for documentation URL; switched from /tree/ to /blob/ pointing to SKILL.md
- **OpenCode Install Detection**: Added install.sh priority paths (OPENCODE_INSTALL_DIR > XDG_BIN_DIR > ~/bin > ~/.opencode/bin) with path dedup and cross-platform executable candidates
- **Provider Auto-Import**: Removed auto-import side effect from useProvidersQuery queryFn; users now trigger import manually via empty state button
- **Manual Backup Validation**: Treat missing database file as error during manual backup to prevent false success toast

### Performance

- **Session Panel Loading**: Parallel directory scanning and head-tail JSONL reading for Codex, OpenClaw, and OpenCode session providers
- **Query Cache Cleanup**: Removed unnecessary TanStack Query cache overhead for Tauri local IPC calls

### Documentation

- **Sponsors**: Added/updated SSSAiCode, Crazyrouter, AICoding, Right Code, and MiniMax sponsor entries across all README languages
- **User Manual**: Added user manual documentation (#979)

### Maintenance

- **Pre-Release Cleanup**: Removed debug logs, fixed clippy warnings, added missing Japanese translations, and formatted code
- **UI Exclusions**: Hidden MCP, Skills, proxy/pricing, stream check, and model test panels for OpenClaw where not applicable

---

## [3.10.3] - 2026-01-30

### Feature Release

This release introduces a generic API format selector, pricing configuration enhancements, and multiple UX improvements.

### Added

- **API Key Link for OpenCode**: API key link support for OpenCode provider form, enabling quick access to provider key management pages
- **AICodeMirror Partner Preset**: Added AICodeMirror partner preset for all apps (Claude, Codex, Gemini, OpenCode)
- **API Format Selector**: Generic API format chooser for Claude providers, replacing the OpenRouter-specific toggle. Supports Anthropic Messages (native) and OpenAI Chat Completions format
- **API Format Presets**: Allow preset providers to specify API format (anthropic or openai_chat) for third-party proxy services
- **Proxy Hint**: Display info toast when switching to OpenAI Chat format provider, reminding users to enable proxy
- **Pricing Config Enhancement**: Per-provider cost multiplier, pricing model source (request/response), request model logging, and enriched usage UI (#781)
- **Skills ZIP Install**: Install skills directly from local ZIP files with recursive scanning support
- **Preferred Terminal**: Choose preferred terminal app per platform (macOS: Terminal.app/iTerm2/Alacritty/Kitty/Ghostty; Windows: cmd/PowerShell/Windows Terminal; Linux: GNOME Terminal/Konsole/Xfce4/Alacritty/Kitty/Ghostty)
- **Silent Startup**: Option to prevent window popup on launch (#713)
- **OpenCode Environment Check**: Version detection with Go path scanning and one-click install from GitHub Releases
- **OpenCode Directory Sync**: Auto-sync all providers to live config on directory change with additive mode support
- **NVIDIA NIM Preset**: New provider preset for Claude and OpenCode with nvidia.svg icon
- **n1n.ai Preset**: New provider preset (#667)
- **Update Badge Icon**: Replace update badge dot with ArrowUpCircle icon
- **Linux ARM64**: CI build support for Linux ARM64 architecture

### Changed

- **API Format Migration**: Migrate api_format from settings_config to ProviderMeta to prevent polluting ~/.claude/settings.json
- **DeepSeek max_tokens**: Remove max_tokens clamp from proxy transform layer
- **Terminal Functions**: Consolidate redundant terminal launch functions
- **Home Dir Utility**: Consolidate get_home_dir into single public function
- **Kimi/Moonshot**: Upgrade provider presets to k2.5 model

### Fixed

- **Codex 404 & Timeout**: Fix 404 errors and connection timeout with custom base_url; improve /v1 prefix handling and system proxy detection (#760)
- **Proxy URL Building**: Fix duplicate /v1/v1 in URL; extend ?beta=true to /v1/chat/completions endpoint
- **OpenRouter Compat Mode**: Improve backward compatibility supporting number and string types
- **Gemini Visibility**: Correct Gemini default visibility to true (#818)
- **Footer Layout**: Correct footer layout in advanced settings tab
- **Claude Code Detection**: Prioritize native install path for detection
- **Tray Menu**: Simplify title labels and optimize menu separators (#796)
- **Duplicate Skills**: Prevent duplicate skill installation from different repos (#778)
- **Windows Tests**: Stabilize test environment (#644)
- **i18n**: Update apiFormatOpenAIChat label to mention proxy requirement
- **Error Display**: Use extractErrorMessage for complete error display in mutations
- **Sponsors**: Add AICodeMirror and reorder sponsor list

---

## [3.10.2] - 2026-01-24

### Patch Release

This maintenance release adds skill sync options and includes important bug fixes.

### Added

- **Skills**: Add skill sync method setting with symlink/copy options
- **Partners**: Add RightCode as official partner

### Fixed

- **Prompts**: Clear prompt file when all prompts are disabled
- **OpenCode**: Preserve extra model fields during serialization
- **Provider Form**: Backfill model fields when editing Claude provider

---

## [3.10.1] - 2026-01-23

### Patch Release

This maintenance release includes important bug fixes for Windows platform, UI improvements, and code quality enhancements.

### Added

- **Provider Icons**: Updated RightCode provider icon with improved visual design

### Changed

- **Proxy Rectifier**: Changed rectifier default state to disabled for better stability
- **Window Settings**: Reordered window settings and updated default values for improved UX
- **UI Layout**: Increased app icon collapse threshold from 3 to 4 icons
- **Code Quality**: Simplified `RectifierConfig` implementation using `#[derive(Default)]`

### Fixed

- **Windows Platform**:
  - Fixed terminal window closing immediately after execution on Windows
  - Corrected OpenCode config path resolution on Windows
- **UI Improvements**:
  - Fixed ProviderIcon color validation to prevent black icons from appearing
  - Unified layout padding across all panels for consistent spacing
  - Fixed panel content alignment with header constraints
- **Code Quality**: Resolved Rust Clippy warnings and applied consistent formatting

---

## [3.10.0] - 2026-01-21

### Feature Release

This release introduces OpenCode support and brings improvements across proxy, usage tracking, and overall UX.

### Added

- **OpenCode Support** - Manage OpenCode providers, MCP servers, and Skills, with first-launch import and full internationalization (#695)
- **Global Proxy** - Add global proxy settings for outbound network requests (#596)
- **Claude Rectifier** - Add thinking signature rectifier for Claude API (#595)
- **Health Check Enhancements** - Configurable prompt and CLI-compatible requests for stream health check (#623)
- **Per-Provider Config** - Support provider-specific configuration and persistence (#663)
- **App Visibility Controls** - Show/hide apps and keep tray menu in sync (Gemini hidden by default)
- **Takeover Compact Mode** - Use a compact AppSwitcher layout when showing 3+ visible apps
- **Keyboard Shortcut** - Press `ESC` to quickly go back/close panels (#670)
- **Terminal Improvements** - Provider-specific terminal button, `fnm` path support, and safer cross-platform launching (#564)
- **WSL Tool Detection** - Detect tool versions in WSL with additional security hardening (#627)
- **Skills Presets** - Add `baoyu-skills` preset repo and auto-supplement missing default repos

### Changed

- **Proxy Logging** - Simplify proxy log output (#585)
- **Pricing Editor UX** - Unify pricing edit modal with `FullScreenPanel`
- **Advanced Settings Layout** - Move rectifier section below failover for better flow
- **OpenRouter Compat Mode** - Disable OpenRouter compatibility mode by default and hide UI toggle

### Fixed

- **Auto Failover** - Switch to P1 immediately when enabling auto failover
- **Provider Edit Dialog** - Fix stale data when reopening provider editor after save (#654)
- **Deeplink** - Support multiple endpoints and prioritize `GOOGLE_GEMINI_BASE_URL` over `GEMINI_BASE_URL` (#597)
- **MCP (WSL)** - Skip `cmd /c` wrapper for WSL target paths (#592)
- **Usage Templates** - Add variable hints and validation fixes; prevent config leaking between providers (#628)
- **Gemini Timeout Format** - Convert timeout params to Gemini CLI format (#580)
- **UI** - Fix Select dropdown rendering in `FullScreenPanel`; auto-apply default icon color when unset
- **Usage UI** - Auto-adapt usage block offset based on action buttons width (#613)
- **Provider Endpoint** - Persist endpoint auto-select state (#611)
- **Provider Form** - Reset baseUrl and apiKey states when switching presets

---

## [3.9.1] - 2026-01-09

### Bug Fix Release

This release focuses on stability improvements and crash prevention.

### Added

- **Crash Logging** - Panic hook captures crash info to `~/.cc-switch/crash.log` with full stack traces (#562)
- **Release Logging** - Enable logging for release builds with automatic rotation (keeps 2 most recent files)
- **AIGoCode Icon** - Added colored icon for AIGoCode provider preset

### Fixed

- **Proxy Panic Prevention** - Graceful degradation when HTTP client initialization fails due to invalid proxy settings; falls back to no_proxy mode (#560)
- **UTF-8 Safety** - Fix potential panic when masking API keys or truncating logs containing multi-byte characters (Chinese, emoji, etc.) (#560)
- **Default Proxy Port** - Change default port from 5000 to 15721 to avoid conflict with macOS AirPlay Receiver (#560)
- **Windows Title** - Display "CC Switch" instead of default "Tauri app" in window title
- **Windows/Linux Spacing** - Remove extra 28px blank space below native titlebar introduced in v3.9.0
- **Flatpak Tray Icon** - Bundle libayatana-appindicator for tray icon support on Flatpak (#556)
- **Provider Preset** - Correct casing from "AiGoCode" to "AIGoCode" to match official branding

---

## [3.9.0] - 2026-01-07

### Stable Release

This stable release includes all changes from `3.9.0-1`, `3.9.0-2`, and `3.9.0-3`.

### Added

- **Local API Proxy** - High-performance local HTTP proxy for Claude Code, Codex, and Gemini CLI (Axum-based)
- **Per-App Takeover** - Independently route each app through the proxy with automatic live-config backup/redirect
- **Auto Failover** - Circuit breaker + smart failover with independent queues and health tracking per app
- **Universal Provider** - Shared provider configurations that can sync to Claude/Codex/Gemini (ideal for API gateways like NewAPI)
- **Provider Search Filter** - Quick filter to find providers by name (#435)
- **Keyboard Shortcut** - Open settings with Command+comma / Ctrl+comma (#436)
- **Deeplink Usage Config** - Import usage query config via deeplink (#400)
- **Provider Icon Colors** - Customize provider icon colors (#385)
- **Skills Multi-App Support** - Skills now support both Claude Code and Codex (#365)
- **Closable Toasts** - Close button for switch toast and all success toasts (#350)
- **Skip First-Run Confirmation** - Option to skip Claude Code first-run confirmation dialog
- **MCP Import** - Import MCP servers from installed apps
- **Common Config Snippet Extraction** - Extract reusable common config snippets from the current provider or editor content (Claude/Codex/Gemini)
- **Usage Enhancements** - Model extraction, request logging improvements, cache hit/creation metrics, and auto-refresh (#455, #508)
- **Error Request Logging** - Detailed logging for proxy requests (#401)
- **Linux Packaging** - Added RPM and Flatpak packaging targets
- **Provider Presets & Icons** - Added/updated partner presets and icons (e.g., MiMo, DMXAPI, Cubence)

### Changed

- **Usage Terminology** - Rename "Cache Read/Write" to "Cache Hit/Creation" across all languages (#508)
- **Model Pricing Data** - Refresh built-in model pricing table (Claude full version IDs, GPT-5 series, Gemini ID formats, and Chinese models) (#508)
- **Proxy Header Forwarding** - Switch to a blacklist approach and improve header passthrough compatibility (#508)
- **Failover Behavior** - Bypass timeout/retry configs when failover is disabled; update default failover timeout and circuit breaker values (#508, #521)
- **Provider Presets** - Update default model versions and change the default Qwen base URL (#517)
- **Skills Management** - Unify Skills management architecture with SSOT + React Query; improve caching for discoverable skills
- **Settings UX** - Reorder items in the Advanced tab for better discoverability
- **Proxy Active Theme** - Apply emerald theme when proxy takeover is active

### Fixed

- **Security** - Security fixes for JavaScript executor and usage script (#151)
- **Usage Timezone & Parsing** - Fix datetime picker timezone handling; improve token parsing/billing for Gemini and Codex formats (#508)
- **Windows Compatibility** - Improve MCP export and version check behavior to avoid terminal popups
- **Windows Startup** - Use system titlebar to prevent black screen on startup
- **WebView Compatibility** - Add fallback for crypto.randomUUID() on older WebViews
- **macOS Autostart** - Use `.app` bundle path to prevent terminal window popups
- **Database** - Add missing schema migrations; show an error dialog on initialization failure with a retry option
- **Import/Export** - Restrict SQL import to CC Switch exported backups only; refresh providers immediately after import
- **Prompts** - Allow saving prompts with empty content
- **MCP Sync** - Skip sync when the target CLI app is not installed
- **Common Config (Codex)** - Preserve MCP server `base_url` during extraction and remove provider-specific `model_providers` blocks
- **Proxy** - Improve takeover detection and stability; clean up model override env vars when switching providers in takeover mode (#508)
- **Skills** - Skip hidden directories during discovery; fix wrong skill repo branch
- **Settings Navigation** - Navigate to About tab when clicking update badge
- **UI** - Fix dialogs not opening on first click and improve window dragging area in `FullScreenPanel`

---

## [3.9.0-3] - 2025-12-29

### Beta Release

Third beta release with important bug fixes for Windows compatibility, UI improvements, and new features.

### Added

- **Universal Provider** - Support for universal provider configurations (#348)
- **Provider Search Filter** - Quick filter to find providers by name (#435)
- **Keyboard Shortcut** - Open settings with Command+comma / Ctrl+comma (#436)
- **Xiaomi MiMo Icon** - Added MiMo icon and Claude provider configuration (#470)
- **Usage Model Extraction** - Extract model info from usage statistics (#455)
- **Skip First-Run Confirmation** - Option to skip Claude Code first-run confirmation dialog
- **Exit Animations** - Added exit animation to FullScreenPanel dialogs
- **Fade Transitions** - Smooth fade transitions for app/view/panel switching

### Fixed

#### Windows
- Wrap npx/npm commands with `cmd /c` for MCP export
- Prevent terminal windows from appearing during version check

#### macOS
- Use .app bundle path for autostart to prevent terminal window popup

#### UI
- Resolve Dialog/Modal not opening on first click (#492)
- Improve dark mode text contrast for form labels
- Reduce header spacing and fix layout shift on view switch
- Prevent header layout shift when switching views

#### Database & Schema
- Add missing base columns migration for proxy_config
- Add backward compatibility check for proxy_config seed insert

#### Other
- Use local timezone and robust DST handling in usage stats (#500)
- Remove deprecated `sync_enabled_to_codex` call
- Gracefully handle invalid Codex config.toml during MCP sync
- Add missing translations for reasoning model and OpenRouter compat mode

### Improved

- **macOS Tray** - Use macOS tray template icon
- **Header Alignment** - Remove macOS titlebar tint, align custom header
- **Shadow Removal** - Cleaner UI by removing shadow styles
- **Code Inspector** - Added code-inspector-plugin for development
- **i18n** - Complete internationalization for usage panel and settings
- **Sponsor Logos** - Made sponsor logos clickable

### Stats

- 35 commits since v3.9.0-2
- 5 files changed in test/lint fixes

---

## [3.9.0-2] - 2025-12-20

### Beta Release

Second beta release focusing on proxy stability, import safety, and provider preset polish.

### Added

- **DMXAPI Partner** - Added DMXAPI as an official partner provider preset
- **Provider Icons** - Added provider icons for OpenRouter, LongCat, ModelScope, and AiHubMix

### Changed

- **Proxy (OpenRouter)** - Switched OpenRouter to passthrough mode for native Claude API

### Fixed

- **Import/Export** - Restrict SQL import to CC Switch exported backups only; refresh providers immediately after import
- **Proxy** - Respect existing Claude token when syncing; add fallback recovery for orphaned takeover state; remove global auto-start flag
- **Windows** - Add minimum window size to Windows platform config
- **UI** - Improve About section UI (#419) and unify header toolbar styling

### Stats

- 13 commits since v3.9.0-1

---

## [3.9.0-1] - 2025-12-18

### Beta Release

This beta release introduces the **Local API Proxy** feature, along with Skills multi-app support, UI improvements, and numerous bug fixes.

### Major Features

#### Local Proxy Server
- **Local HTTP Proxy** - High-performance proxy server built on Axum framework
- **Multi-app Support** - Unified proxy for Claude Code, Codex, and Gemini CLI API requests
- **Per-app Takeover** - Independent control over which apps route through the proxy
- **Live Config Takeover** - Automatically backs up and redirects CLI configurations to local proxy

#### Auto Failover
- **Circuit Breaker** - Automatically detects provider failures and triggers protection
- **Smart Failover** - Automatically switches to backup provider when current one is unavailable
- **Health Tracking** - Real-time monitoring of provider availability
- **Independent Failover Queues** - Each app maintains its own failover queue

#### Monitoring
- **Request Logging** - Detailed logging of all proxy requests
- **Usage Statistics** - Token consumption, latency, success rate metrics
- **Real-time Status** - Frontend displays proxy status and statistics

#### Skills Multi-App Support
- **Multi-app Support** - Skills now support both Claude and Codex (#365)
- **Multi-app Migration** - Existing Skills auto-migrate to multi-app structure (#378)
- **Installation Path Fix** - Use directory basename for skill installation path (#358)

### Added
- **Provider Icon Colors** - Customize provider icon colors (#385)
- **Deeplink Usage Config** - Import usage query config via deeplink (#400)
- **Error Request Logging** - Detailed logging for proxy requests (#401)
- **Closable Toast** - Added close button to switch notification toast (#350)
- **Icon Color Component** - ProviderIcon component supports color prop (#384)

### Fixed

#### Proxy Related
- Takeover Codex base_url via model_provider
- Harden crash recovery with fallback detection
- Sync UI when active provider differs from current setting
- Resolve circuit breaker race condition and error classification
- Stabilize live takeover and provider editing
- Reset health badges when proxy stops
- Retry failover for all HTTP errors including 4xx
- Fix HalfOpen counter underflow and config field inconsistencies
- Resolve circuit breaker state persistence and HalfOpen deadlock
- Auto-recover live config after abnormal exit
- Update live backup when hot-switching provider in proxy mode
- Wait for server shutdown before exiting app
- Disable auto-start on app launch by resetting enabled flag on stop
- Sync live config tokens to database before takeover
- Resolve 404 error and auto-setup proxy targets

#### MCP Related
- Skip sync when target CLI app is not installed
- Improve upsert and import robustness
- Use browser-compatible platform detection for MCP presets

#### UI Related
- Restore fade transition for Skills button
- Add close button to all success toasts
- Prevent card jitter when health badge appears
- Update SettingsPage tab styles (#342)

#### Other
- Fix Azure website link (#407)
- Add fallback to provider config for usage credentials (#360)
- Fix Windows black screen on startup (use system titlebar)
- Add fallback for crypto.randomUUID() on older WebViews
- Use correct npm package for Codex CLI version check
- Security fixes for JavaScript executor and usage script (#151)

### Improved
- **Proxy Active Theme** - Apply emerald theme when proxy takeover is active
- **Card Animation** - Improved provider card hover animation
- **Remove Restart Prompt** - No longer prompts restart when switching providers

### Technical
- Implement per-app takeover mode
- Proxy module contains 20+ Rust files with complete layered architecture
- Add 5 new database tables for proxy functionality
- Modularize handlers.rs to reduce code duplication
- Remove is_proxy_target in favor of failover_queue

### Stats
- 55 commits since v3.8.2
- 164 files changed
- +22,164 / -570 lines

---

## [3.8.0] - 2025-11-28

### Major Updates

- **Persistence architecture upgrade** - Moved from single JSON storage to SQLite + JSON dual-layer; added schema versioning, transactions, and SQL import/export; first launch auto-migrates `config.json` to SQLite while keeping originals safe.
- **Brand new UI** - Full layout redesign, unified component/ConfirmDialog styles, smoother animations, overscroll disabled; Tailwind CSS downgraded to v3.4 for compatibility.
- **Japanese language support** - UI now localized in Chinese/English/Japanese.

### Added

- **Skills recursive scanning** - Discovers nested `SKILL.md` files across multi-level directories; same-name skills allowed by full-path dedup.
- **Provider icons** - Presets ship with default icons; custom icon colors; icons retained when duplicating providers.
- **Auto launch on startup** - One-click enable/disable using Registry/LaunchAgent/XDG autostart.
- **Provider preset** - Added MiniMax partner preset.
- **Form validation** - Required fields get real-time validation and unified toast messaging.

### Fixed

- **Custom endpoints loss** - Switched provider updates to `UPDATE` to avoid cascade deletes from `INSERT OR REPLACE`.
- **Gemini config writing** - Correctly writes custom env vars to `.env` and keeps auth configs isolated.
- **Provider validation** - Handles missing current provider IDs and preserves icon fields on duplicate.
- **Linux rendering** - Fixed WebKitGTK DMA-BUF rendering and preserved user `.desktop` customizations.
- **Misc** - Removed redundant usage queries; corrected DMXAPI auth token field; restored missing deeplink translations; fixed usage script template init.

### Technical

- **Database modules** - Added `schema`, `backup`, `migration`, and DAO layers for providers/MCP/prompts/skills/settings.
- **Service modularization** - Split provider service into live/auth/endpoints/usage modules; deeplink parsing/import logic modularized.
- **Code cleanup** - Removed legacy JSON-era import/export, unused MCP types; unified error handling; tests migrated to SQLite backend and MSW handlers updated.

### Migration Notes

- First launch auto-migrates data from `config.json` to SQLite and device settings to `settings.json`; originals kept; error dialog on failure; dry-run supported.

### Stats

- 51 commits since v3.7.1; 207 files changed; +17,297 / -6,870 lines. See [release-note-v3.8.0](docs/release-notes/v3.8.0-en.md) for details.

---

## [3.7.1] - 2025-11-22

### Fixed

- **Skills third-party repository installation** (#268) - Fixed installation failure for skills repositories with custom subdirectories (e.g., `ComposioHQ/awesome-claude-skills`)
- **Gemini configuration persistence** - Resolved issue where settings.json edits were lost when switching providers
- **Dialog overlay click protection** - Prevented dialogs from closing when clicking outside, avoiding accidental form data loss (affects 11 dialog components)

### Added

- **Gemini configuration directory support** (#255) - Added custom configuration directory option for Gemini in settings
- **ArchLinux installation support** (#259) - Added AUR installation via `paru -S cc-switch-bin`

### Improved

- **Skills error messages i18n** - Added 28+ detailed error messages (English & Chinese) with specific resolution suggestions
- **Download timeout** - Extended from 15s to 60s to reduce network-related false positives
- **Code formatting** - Applied unified Rust (`cargo fmt`) and TypeScript (`prettier`) formatting standards

### Reverted

- **Auto-launch on system startup** - Temporarily reverted feature pending further testing and optimization

---

## [3.7.0] - 2025-11-19

### Major Features

#### Gemini CLI Integration

- **Complete Gemini CLI support** - Third major application added alongside Claude Code and Codex
- **Dual-file configuration** - Support for both `.env` and `settings.json` file formats
- **Environment variable detection** - Auto-detect `GOOGLE_GEMINI_BASE_URL`, `GEMINI_MODEL`, etc.
- **MCP management** - Full MCP configuration capabilities for Gemini
- **Provider presets**
  - Google Official (OAuth authentication)
  - PackyCode (partner integration)
  - Custom endpoint support
- **Deep link support** - Import Gemini providers via `ccswitch://` protocol
- **System tray integration** - Quick-switch Gemini providers from tray menu
- **Backend modules** - New `gemini_config.rs` (20KB) and `gemini_mcp.rs`

#### MCP v3.7.0 Unified Architecture

- **Unified management panel** - Single interface for Claude/Codex/Gemini MCP servers
- **SSE transport type** - New Server-Sent Events support alongside stdio/http
- **Smart JSON parser** - Fault-tolerant parsing of various MCP config formats
- **Extended field support** - Preserve custom fields in Codex TOML conversion
- **Codex format correction** - Proper `[mcp_servers]` format (auto-cleanup of incorrect `[mcp.servers]`)
- **Import/export system** - Unified import from Claude/Codex/Gemini live configs
- **UX improvements**
  - Default app selection in forms
  - JSON formatter for config validation
  - Improved layout and visual hierarchy
  - Better validation error messages

#### Claude Skills Management System

- **GitHub repository integration** - Auto-scan and discover skills from GitHub repos
- **Pre-configured repositories**
  - `ComposioHQ/awesome-claude-skills` (curated collection)
  - `anthropics/skills` (official Anthropic skills)
  - `cexll/myclaude` (community, with subdirectory scanning)
- **Lifecycle management**
  - One-click install to `~/.claude/skills/`
  - Safe uninstall with state tracking
  - Update checking (infrastructure ready)
- **Custom repository support** - Add any GitHub repo as a skill source
- **Subdirectory scanning** - Optional `skillsPath` for repos with nested skill directories
- **Backend architecture** - `SkillService` (526 lines) with GitHub API integration
- **Frontend interface**
  - SkillsPage: Browse and manage skills
  - SkillCard: Visual skill presentation
  - RepoManager: Repository management dialog
- **State persistence** - Installation state stored in `skills.json`
- **Full i18n support** - Complete Chinese/English translations (47+ keys)

#### Prompts (System Prompts) Management

- **Multi-preset management** - Create, edit, and switch between multiple system prompts
- **Cross-app support**
  - Claude: `~/.claude/CLAUDE.md`
  - Codex: `~/.codex/AGENTS.md`
  - Gemini: `~/.gemini/GEMINI.md`
- **Markdown editor** - Full-featured CodeMirror 6 editor with syntax highlighting
- **Smart synchronization**
  - Auto-write to live files on enable
  - Content backfill protection (save current before switching)
  - First-launch auto-import from live files
- **Single-active enforcement** - Only one prompt can be active at a time
- **Delete protection** - Cannot delete active prompts
- **Backend service** - `PromptService` (213 lines) with CRUD operations
- **Frontend components**
  - PromptPanel: Main management interface (177 lines)
  - PromptFormModal: Edit dialog with validation (160 lines)
  - MarkdownEditor: CodeMirror integration (159 lines)
  - usePromptActions: Business logic hook (152 lines)
- **Full i18n support** - Complete Chinese/English translations (41+ keys)

#### Deep Link Protocol (ccswitch://)

- **Protocol registration** - `ccswitch://` URL scheme for one-click imports
- **Provider import** - Import provider configurations from URLs or shared links
- **Lifecycle integration** - Deep link handling integrated into app startup
- **Cross-platform support** - Works on Windows, macOS, and Linux

#### Environment Variable Conflict Detection

- **Claude & Codex detection** - Identify conflicting environment variables
- **Gemini auto-detection** - Automatic environment variable discovery
- **Conflict management** - UI for resolving configuration conflicts
- **Prevention system** - Warn before overwriting existing configurations

### New Features

#### Provider Management

- **DouBaoSeed preset** - Added ByteDance's DouBao provider
- **Kimi For Coding** - Moonshot AI coding assistant
- **BaiLing preset** - BaiLing AI integration
- **Removed AnyRouter preset** - Discontinued provider
- **Model configuration** - Support for custom model names in Codex and Gemini
- **Provider notes field** - Add custom notes to providers for better organization

#### Configuration Management

- **Common config migration** - Moved Claude common config snippets from localStorage to `config.json`
- **Unified persistence** - Common config snippets now shared across all apps
- **Auto-import on first launch** - Automatically import configs from live files on first run
- **Backfill priority fix** - Correct priority handling when enabling prompts

#### UI/UX Improvements

- **macOS native design** - Migrated color scheme to macOS native design system
- **Window centering** - Default window position centered on screen
- **Password input fixes** - Disabled Edge/IE reveal and clear buttons
- **URL overflow prevention** - Fixed overflow in provider cards
- **Error notification enhancement** - Copy-to-clipboard for error messages
- **Tray menu sync** - Real-time sync after drag-and-drop sorting

### Improvements

#### Architecture

- **MCP v3.7.0 cleanup** - Removed legacy code and warnings
- **Unified structure** - Default initialization with v3.7.0 unified structure
- **Backward compatibility** - Compilation fixes for older configs
- **Code formatting** - Applied consistent formatting across backend and frontend

#### Platform Compatibility

- **Windows fix** - Resolved winreg API compatibility issue (v0.52)
- **Safe pattern matching** - Replaced `unwrap()` with safe patterns in tray menu

#### Configuration

- **MCP sync on switch** - Sync MCP configs for all apps when switching providers
- **Gemini form sync** - Fixed form fields syncing with environment editor
- **Gemini config reading** - Read from both `.env` and `settings.json`
- **Validation improvements** - Enhanced input validation and boundary checks

#### Internationalization

- **JSON syntax fixes** - Resolved syntax errors in locale files
- **App name i18n** - Added internationalization support for app names
- **Deduplicated labels** - Reused providerForm keys to reduce duplication
- **Gemini MCP title** - Added missing Gemini MCP panel title

### Bug Fixes

#### Critical Fixes

- **Usage script validation** - Added input validation and boundary checks
- **Gemini validation** - Relaxed validation when adding providers
- **TOML quote normalization** - Handle CJK quotes to prevent parsing errors
- **MCP field preservation** - Preserve custom fields in Codex TOML editor
- **Password input** - Fixed white screen crash (FormLabel → Label)

#### Stability

- **Tray menu safety** - Replaced unwrap with safe pattern matching
- **Error isolation** - Tray menu update failures don't block main operations
- **Import classification** - Set category to custom for imported default configs

#### UI Fixes

- **Model placeholders** - Removed misleading model input placeholders
- **Base URL population** - Auto-fill base URL for non-official providers
- **Drag sort sync** - Fixed tray menu order after drag-and-drop

### Technical Improvements

#### Code Quality

- **Type safety** - Complete TypeScript type coverage across codebase
- **Test improvements** - Simplified boolean assertions in tests
- **Clippy warnings** - Fixed `uninlined_format_args` warnings
- **Code refactoring** - Extracted templates, optimized logic flows

#### Dependencies

- **Tauri** - Updated to 2.8.x series
- **Rust dependencies** - Added `anyhow`, `zip`, `serde_yaml`, `tempfile` for Skills
- **Frontend dependencies** - Added CodeMirror 6 packages for Markdown editor
- **winreg** - Updated to v0.52 (Windows compatibility)

#### Performance

- **Startup optimization** - Removed legacy migration scanning
- **Lock management** - Improved RwLock usage to prevent deadlocks
- **Background query** - Enabled background mode for usage polling

### Statistics

- **Total commits**: 85 commits from v3.6.0 to v3.7.0
- **Code changes**: 152 files changed, 18,104 insertions(+), 3,732 deletions(-)
- **New modules**:
  - Skills: 2,034 lines (21 files)
  - Prompts: 1,302 lines (20 files)
  - Gemini: ~1,000 lines (multiple files)
  - MCP refactor: ~3,000 lines (refactored)

### Strategic Positioning

v3.7.0 represents a major evolution from "Provider Switcher" to **"All-in-One AI CLI Management Platform"**:

1. **Capability Extension** - Skills provide external ability integration
2. **Behavior Customization** - Prompts enable AI personality presets
3. **Configuration Unification** - MCP v3.7.0 eliminates app silos
4. **Ecosystem Openness** - Deep links enable community sharing
5. **Multi-AI Support** - Claude/Codex/Gemini trinity
6. **Intelligent Detection** - Auto-discovery of environment conflicts

### Notes

- Users upgrading from v3.1.0 or earlier should first upgrade to v3.2.x for one-time migration
- Skills and Prompts management are new features requiring no migration
- Gemini CLI support requires Gemini CLI to be installed separately
- MCP v3.7.0 unified structure is backward compatible with previous configs

## [3.6.0] - 2025-11-07

### ✨ New Features

- **Provider Duplicate** - Quick duplicate existing provider configurations for easy variant creation
- **Edit Mode Toggle** - Show/hide drag handles to optimize editing experience
- **Custom Endpoint Management** - Support multi-endpoint configuration for aggregator providers
- **Usage Query Enhancements**
  - Auto-refresh interval: Support periodic automatic usage query
  - Test Script API: Validate JavaScript scripts before execution
  - Template system expansion: Custom blank template, support for access token and user ID parameters
- **Configuration Editor Improvements**
  - Add JSON format button
  - Real-time TOML syntax validation for Codex configuration
- **Auto-sync on Directory Change** - When switching Claude/Codex config directories (e.g., WSL environment), automatically sync current provider to new directory without manual operation
- **Load Live Config When Editing Active Provider** - When editing the currently active provider, prioritize displaying the actual effective configuration to protect user manual modifications
- **New Provider Presets** - DMXAPI, Azure Codex, AnyRouter, AiHubMix, MiniMax
- **Partner Promotion Mechanism** - Support ecosystem partner promotion (e.g., Zhipu GLM Z.ai)

### 🔧 Improvements

- **Configuration Directory Switching**
  - Introduced unified post-change sync utility (`postChangeSync.ts`)
  - Auto-sync current providers to new directory when changing Claude/Codex config directories
  - Perfect support for WSL environment switching
  - Auto-sync after config import to ensure immediate effectiveness
  - Use Result pattern for graceful error handling without blocking main flow
  - Distinguish "fully successful" and "partially successful" states for precise user feedback
- **UI/UX Enhancements**
  - Provider cards: Unique icons and color identification
  - Unified border design system across all components
  - Drag interaction optimization: Push effect animation, improved handle icons
  - Enhanced current provider visual feedback
  - Dialog size standardization and layout consistency
  - Form experience: Optimized model placeholders, simplified provider hints, category-specific hints
- **Complete Internationalization Coverage**
  - Error messages internationalization
  - Tray menu internationalization
  - All UI components internationalization
- **Usage Display Moved Inline** - Usage display moved next to enable button

### 🐛 Bug Fixes

- **Configuration Sync**
  - Fixed `apiKeyUrl` priority issue
  - Fixed MCP sync-to-other-side functionality failure
  - Fixed sync issues after config import
  - Prevent silent fallback and data loss on config error
- **Usage Query**
  - Fixed auto-query interval timing issue
  - Ensure refresh button shows loading animation on click
- **UI Issues**
  - Fixed name collision error (`get_init_error` command)
  - Fixed language setting rollback after successful save
  - Fixed language switch state reset (dependency cycle)
  - Fixed edit mode button alignment
- **Configuration Management**
  - Fixed Codex API Key auto-sync
  - Fixed endpoint speed test functionality
  - Fixed provider duplicate insertion position (next to original provider)
  - Fixed custom endpoint preservation in edit mode
- **Startup Issues**
  - Force exit on config error (no silent fallback)
  - Eliminate code duplication causing initialization errors

### 🏗️ Technical Improvements (For Developers)

**Backend Refactoring (Rust)** - Completed 5-phase refactoring:

- **Phase 1**: Unified error handling (`AppError` + i18n error messages)
- **Phase 2**: Command layer split by domain (`commands/{provider,mcp,config,settings,plugin,misc}.rs`)
- **Phase 3**: Integration tests and transaction mechanism (config snapshot + failure rollback)
- **Phase 4**: Extracted Service layer (`services/{provider,mcp,config,speedtest}.rs`)
- **Phase 5**: Concurrency optimization (`RwLock` instead of `Mutex`, scoped guard to avoid deadlock)

**Frontend Refactoring (React + TypeScript)** - Completed 4-stage refactoring:

- **Stage 1**: Test infrastructure (vitest + MSW + @testing-library/react)
- **Stage 2**: Extracted custom hooks (`useProviderActions`, `useMcpActions`, `useSettings`, `useImportExport`, etc.)
- **Stage 3**: Component splitting and business logic extraction
- **Stage 4**: Code cleanup and formatting unification

**Testing System**:

- Hooks unit tests 100% coverage
- Integration tests covering key processes (App, SettingsDialog, MCP Panel)
- MSW mocking backend API to ensure test independence

**Code Quality**:

- Unified parameter format: All Tauri commands migrated to camelCase (Tauri 2 specification)
- `AppType` renamed to `AppId`: Semantically clearer
- Unified parsing with `FromStr` trait: Centralized `app` parameter parsing
- Eliminate code duplication: DRY violations cleanup
- Remove unused code: `missing_param` helper function, deprecated `tauri-api.ts`, redundant `KimiModelSelector` component

**Internal Optimizations**:

- **Removed Legacy Migration Logic**: v3.6 removed v1 config auto-migration and copy file scanning logic
  - ✅ **Impact**: Improved startup performance, cleaner code
  - ✅ **Compatibility**: v2 format configs fully compatible, no action required
  - ⚠️ **Note**: Users upgrading from v3.1.0 or earlier should first upgrade to v3.2.x or v3.5.x for one-time migration, then upgrade to v3.6
- **Command Parameter Standardization**: Backend unified to use `app` parameter (values: `claude` or `codex`)
  - ✅ **Impact**: More standardized code, friendlier error prompts
  - ✅ **Compatibility**: Frontend fully adapted, users don't need to care about this change

### 📦 Dependencies

- Updated to Tauri 2.8.x
- Updated to TailwindCSS 4.x
- Updated to TanStack Query v5.90.x
- Maintained React 18.2.x and TypeScript 5.3.x

## [3.5.0] - 2025-01-15

### ⚠ Breaking Changes

- Tauri commands only accept the `app` parameter (`claude`/`codex`); removed `app_type`/`appType` compatibility.
- Frontend types are standardized to `AppId` (removed `AppType` export); variable naming is standardized to `appId`.

### ✨ New Features

- **MCP (Model Context Protocol) Management** - Complete MCP server configuration management system
  - Add, edit, delete, and toggle MCP servers in `~/.claude.json`
  - Support for stdio and http server types with command validation
  - Built-in templates for popular MCP servers (mcp-fetch, etc.)
  - Real-time enable/disable toggle for MCP servers
  - Atomic file writing to prevent configuration corruption
- **Configuration Import/Export** - Backup and restore your provider configurations
  - Export all configurations to JSON file with one click
  - Import configurations with validation and automatic backup
  - Automatic backup rotation (keeps 10 most recent backups)
  - Progress modal with detailed status feedback
- **Endpoint Speed Testing** - Test API endpoint response times
  - Measure latency to different provider endpoints
  - Visual indicators for connection quality
  - Help users choose the fastest provider

### 🔧 Improvements

- Complete internationalization (i18n) coverage for all UI components
- Enhanced error handling and user feedback throughout the application
- Improved configuration file management with better validation
- Added new provider presets: Longcat, kat-coder
- Updated GLM provider configurations with latest models
- Refined UI/UX with better spacing, icons, and visual feedback
- Enhanced tray menu functionality and responsiveness
- **Standardized release artifact naming** - All platform releases now use consistent version-tagged filenames:
  - macOS: `CC-Switch-v{version}-macOS.tar.gz` / `.zip`
  - Windows: `CC-Switch-v{version}-Windows.msi` / `-Portable.zip`
  - Linux: `CC-Switch-v{version}-Linux.AppImage` / `.deb`

### 🐛 Bug Fixes

- Fixed layout shifts during provider switching
- Improved config file path handling across different platforms
- Better error messages for configuration validation failures
- Fixed various edge cases in configuration import/export

### 📦 Technical Details

- Enhanced `import_export.rs` module with backup management
- New `claude_mcp.rs` module for MCP configuration handling
- Improved state management and lock handling in Rust backend
- Better TypeScript type safety across the codebase

## [3.4.0] - 2025-10-01

### ✨ Features

- Enable internationalization via i18next with a Chinese default and English fallback, plus an in-app language switcher
- Add Claude plugin sync while retiring the legacy VS Code integration controls (Codex no longer requires settings.json edits)
- Extend provider presets with optional API key URLs and updated models, including DeepSeek-V3.1-Terminus and Qwen3-Max
- Support portable mode launches and enforce a single running instance to avoid conflicts

### 🔧 Improvements

- Allow minimizing the window to the system tray and add macOS Dock visibility management for tray workflows
- Refresh the Settings modal with a scrollable layout, save icon, and cleaner language section
- Smooth provider toggle states with consistent button widths/icons and prevent layout shifts when switching between Claude and Codex
- Adjust the Windows MSI installer to target per-user LocalAppData and improve component tracking reliability

### 🐛 Fixes

- Remove the unnecessary OpenAI auth requirement from third-party provider configurations
- Fix layout shifts while switching app types with Claude plugin sync enabled
- Align Enable/In Use button states to avoid visual jank across app views

## [3.3.0] - 2025-09-22

### ✨ Features

- Add “Apply to VS Code / Remove from VS Code” actions on provider cards, writing settings for Code/Insiders/VSCodium variants _(Removed in 3.4.x)_
- Enable VS Code auto-sync by default with window broadcast and tray hooks so Codex switches sync silently _(Removed in 3.4.x)_
- Extend the Codex provider wizard with display name, dedicated API key URL, and clearer guidance
- Introduce shared common config snippets with JSON/TOML reuse, validation, and consistent error surfaces

### 🔧 Improvements

- Keep the tray menu responsive when the window is hidden and standardize button styling and copy
- Disable modal backdrop blur on Linux (WebKitGTK/Wayland) to avoid freezes; restore the window when clicking the macOS Dock icon
- Support overriding config directories on WSL, refine placeholders/descriptions, and fix VS Code button wrapping on Windows
- Add a `created_at` timestamp to provider records for future sorting and analytics

### 🐛 Fixes

- Correct regex escapes and common snippet trimming in the Codex wizard to prevent validation issues
- Harden the VS Code sync flow with more reliable TOML/JSON parsing while reducing layout jank
- Bundle `@codemirror/lint` to reinstate live linting in config editors

## [3.2.0] - 2025-09-13

### ✨ New Features

- System tray provider switching with dynamic menu for Claude/Codex
- Frontend receives `provider-switched` events and refreshes active app
- Built-in update flow via Tauri Updater plugin with dismissible UpdateBadge

### 🔧 Improvements

- Single source of truth for provider configs; no duplicate copy files
- One-time migration imports existing copies into `config.json` and archives originals
- Duplicate provider de-duplication by name + API key at startup
- Atomic writes for Codex `auth.json` + `config.toml` with rollback on failure
- Logging standardized (Rust): use `log::{info,warn,error}` instead of stdout prints
- Tailwind v4 integration and refined dark mode handling

### 🐛 Fixes

- Remove/minimize debug console logs in production builds
- Fix CSS minifier warnings for scrollbar pseudo-elements
- Prettier formatting across codebase for consistent style

### 📦 Dependencies

- Tauri: 2.8.x (core, updater, process, opener, log plugins)
- React: 18.2.x · TypeScript: 5.3.x · Vite: 5.x

### 🔄 Notes

- `connect-src` CSP remains permissive for compatibility; can be tightened later as needed

## [3.1.1] - 2025-09-03

### 🐛 Bug Fixes

- Fixed the default codex config.toml to match the latest modifications
- Improved provider configuration UX with custom option

### 📝 Documentation

- Updated README with latest information

## [3.1.0] - 2025-09-01

### ✨ New Features

- **Added Codex application support** - Now supports both Claude Code and Codex configuration management
  - Manage auth.json and config.toml for Codex
  - Support for backup and restore operations
  - Preset providers for Codex (Official, PackyCode)
  - API Key auto-write to auth.json when using presets
- **New UI components**
  - App switcher with segmented control design
  - Dual editor form for Codex configuration
  - Pills-style app switcher with consistent button widths
- **Enhanced configuration management**
  - Multi-app config v2 structure (claude/codex)
  - Automatic v1→v2 migration with backup
  - OPENAI_API_KEY validation for non-official presets
  - TOML syntax validation for config.toml

### 🔧 Technical Improvements

- Unified Tauri command API with app_type parameter
- Backward compatibility for app/appType parameters
- Added get_config_status/open_config_folder/open_external commands
- Improved error handling for empty config.toml

### 🐛 Bug Fixes

- Fixed config path reporting and folder opening for Codex
- Corrected default import behavior when main config is missing
- Fixed non_snake_case warnings in commands.rs

## [3.0.0] - 2025-08-27

### 🚀 Major Changes

- **Complete migration from Electron to Tauri 2.0** - The application has been completely rewritten using Tauri, resulting in:
  - **90% reduction in bundle size** (from ~150MB to ~15MB)
  - **Significantly improved startup performance**
  - **Native system integration** without Chromium overhead
  - **Enhanced security** with Rust backend

### ✨ New Features

- **Native window controls** with transparent title bar on macOS
- **Improved file system operations** using Rust for better performance
- **Enhanced security model** with explicit permission declarations
- **Better platform detection** using Tauri's native APIs

### 🔧 Technical Improvements

- Migrated from Electron IPC to Tauri command system
- Replaced Node.js file operations with Rust implementations
- Implemented proper CSP (Content Security Policy) for enhanced security
- Added TypeScript strict mode for better type safety
- Integrated Rust cargo fmt and clippy for code quality

### 🐛 Bug Fixes

- Fixed bundle identifier conflict on macOS (changed from .app to .desktop)
- Resolved platform detection issues
- Improved error handling in configuration management

### 📦 Dependencies

- **Tauri**: 2.8.2
- **React**: 18.2.0
- **TypeScript**: 5.3.0
- **Vite**: 5.0.0

### 🔄 Migration Notes

For users upgrading from v2.x (Electron version):

- Configuration files remain compatible - no action required
- The app will automatically migrate your existing provider configurations
- Window position and size preferences have been reset to defaults

#### Backup on v1→v2 Migration (cc-switch internal config)

- When the app detects an old v1 config structure at `~/.cc-switch/config.json`, it now creates a timestamped backup before writing the new v2 structure.
- Backup location: `~/.cc-switch/config.v1.backup.<timestamp>.json`
- This only concerns cc-switch's own metadata file; your actual provider files under `~/.claude/` and `~/.codex/` are untouched.

### 🛠️ Development

- Added `pnpm typecheck` command for TypeScript validation
- Added `pnpm format` and `pnpm format:check` for code formatting
- Rust code now uses cargo fmt for consistent formatting

## [2.0.0] - Previous Electron Release

### Features

- Multi-provider configuration management
- Quick provider switching
- Import/export configurations
- Preset provider templates

---

## [1.0.0] - Initial Release

### Features

- Basic provider management
- Claude Code integration
- Configuration file handling
