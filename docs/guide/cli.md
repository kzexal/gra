# CLI & admin

## `gra doctor`

Quick connectivity check for cookies / an Instagram account — useful before
starting the daemon:

```sh
gra doctor --cookies "sessionid=...; csrftoken=...; ds_user_id=..." --username someuser
gra doctor --cookies cookies.txt --user-agent "Mozilla/5.0 ..."
```

Cookies can be a `k=v; k2=v2` string, cookies.txt content, or a browser
cookie table.

## `gra global add|list`

The **global account catalog** is a server-owner feature, managed outside the
bot (it is never shown to users). Entries are seeded at startup from
`[[global_accounts]]` in the config, or added on demand:

```sh
gra global add heyhelen_asmr --interval 1800
gra global list
```

`add` also fetches the profile so the catalog row carries current stats.
Global accounts are informational/tooling entities: they are not polled and
not visible in the bot. Regular users only see the accounts they added or
subscribed to.

## Logs

By default logs go to stderr. Set `log_file` to also write to a file:

```toml
log_file = "gra.log"   # gra.log.2026-08-10, rotated daily, 7 kept
```

All failures are logged with their full error chain (`source`-style), and
affected users are notified once per hour per account in the bot.
