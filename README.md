# simplr

A terminal app for writing and organizing hour registrations in
[Simplicate](https://www.simplicate.com/). It shows a day timeline next to a
chat with Claude, who drafts your hours from what you tell it. Nothing is
written to Simplicate until you accept it.

It also connects to [Plane](https://plane.so) (tickets) and GitLab (merge
requests), so Claude can look up ticket keys for your notes and update tickets
when you ask.

## How it works

- The left pane is a timeline of the day's registered hours. The right pane is
  a chat with a headless `claude` session that only has simplr's own tools.
- Claude changes hours through `propose`: the changes show up as ghost blocks
  on the timeline, and you press `y` to apply them or `n` to discard them.
- Plane and GitLab changes (renaming or moving a ticket, renaming a merge
  request) apply immediately, and only when you ask for them.
- Your registration conventions live in `rules.md`. Claude reads it every
  session and adds a rule when you correct it.

### Plane tools

Claude can search and read tickets and create or update them: title, state,
assignees, priority, cycle and modules.

- `find_tickets`, `get_ticket`, `create_ticket`, `update_ticket`
  `get_ticket` reads any ticket by key; `find_tickets` with `search_all` searches
  every ticket in Plane (any state), not just the synced ones.
- `list_cycles` shows a project's cycles (sprints) and the tickets in each.
  `update_ticket` takes a `cycle`: a name, `current`, `next`, or `none`.
- `list_modules` shows a project's modules and the tickets in each. A ticket
  can be in several, so `update_ticket` takes `add_modules` and
  `remove_modules`. Plane only reports a module's members one module at a time,
  so this takes about a second per module.

Plane allows one request per second per API key, and simplr paces itself to
stay under that. Tickets are cached in `~/.cache/simplr/plane.redb` and synced
incrementally.

### GitLab tools

`find_mrs` lists your open merge requests (the MRs pane), or merged/closed/all
with `state`. `get_mr` reads any merge request by `path!iid` or URL. `update_mr`
renames one of yours. None of this changes what the pane shows.


### Other Claude sessions

While simplr runs, its Claude session is listed as `simplr` to your other
Claude Code sessions on the same machine, so they can ask it about tickets
(`SendMessage` to `simplr`). Their questions and its lookups show up in the
chat. It only answers questions; changes still have to come from you.

## Requirements

- Rust (edition 2024) and a `claude` CLI on your `PATH`
- A Simplicate API key and secret
- Optionally a Plane API key and a GitLab token

A Nix shell is provided: `nix-shell` (or `direnv allow`) gives you cargo,
clippy and rustfmt.

## Setup

Config lives in `~/.config/simplr/`.

`config.toml`:

```toml
base_url = "https://your-company.simplicate.nl"
employee_id = "employee:..."   # whose hours these are
model = "sonnet"               # optional, passed to `claude --model`
week_hours = 32                # optional, `/submit` warns below this

[plane]                        # optional
base_url = "https://api.plane.so"
workspace = "your-workspace"

[gitlab]                       # optional
base_url = "https://gitlab.com"
```

`credentials` (keep it mode 600, it is read separately so it stays out of any
dotfiles repo):

```
api_key=...
api_secret=...
plane_api_key=...
gitlab_token=...
```

`rules.md` is created from `src/default_rules.md` and edited by you and Claude.

## Usage

```
cargo run --release            # the TUI
cargo run --release -- ask "..."   # one chat turn without the TUI (for debugging)
cargo run --release -- whoami      # which Simplicate employee you are
cargo run --release -- day [YYYY-MM-DD]   # print a day's hours
```

Timeline keys: `h`/`l` previous/next day, `H`/`L` previous/next week, `t`
today, `j`/`k` select an entry, `d` propose deleting it, `y`/`n` apply or
discard a proposal, `i` or `Enter` to chat, `q` to quit.

Chat commands: `/clear`, `/model [name]`, `/submit [yes]` (submit the week; it warns first if you are under `week_hours`).

## Development

```
cargo test
cargo clippy
```
