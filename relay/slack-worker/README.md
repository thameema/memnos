# memnos Slack relay

A small Cloudflare Worker that lets people connect Slack to memnos with one click,
without creating their own Slack app. The hosted instance is `relay.memnos.net`;
you can run your own.

## What it stores

- **Messages and events: never.** They are forwarded to the connected memnos server or dropped.
- **Pairing (5 minutes at most):** during "Connect with Slack" the bot token is held until
  memnos claims it once with the confirmation code, then deleted. An unclaimed pairing is
  deleted after 5 minutes, or after 5 wrong codes.
- **Per workspace:** only the SHA-256 hash of the relay token.

Events and the bot token pass through the relay in clear text (TLS in transit). If that is
not acceptable, use *Advanced: Self-Hosted Private App* in MEMNOS.app, which talks to Slack
directly over Socket Mode.

## Things to know

- Only a Slack workspace **admin or owner** can connect.
- After **Allow**, Slack's page shows a 6-character code that must be pasted into MEMNOS.app.
  Never send that code to anyone: it is what stops a sign-in link from another person
  connecting your workspace to their memnos.
- One memnos connection per workspace. A new confirmed connection replaces the previous one;
  an unfinished sign-in changes nothing.

## Deploy

1. Create a Slack app at <https://api.slack.com/apps> from the manifest below
   (replace the host with yours).
2. `wrangler secret put SLACK_CLIENT_ID`, `SLACK_CLIENT_SECRET` and `SLACK_SIGNING_SECRET`
   (all under *Basic Information* in the Slack app).
3. Set your domain in `wrangler.toml`, then `wrangler deploy`.
4. Point memnos at it with `MEMNOS_SLACK_RELAY_URL=https://relay.example.com`.
5. To let other workspaces install it, enable *Manage Distribution* in the Slack app.

```yaml
display_information:
  name: memnos
  description: Your agents' memory and channels, from your phone
features:
  app_home:
    messages_tab_enabled: true
    messages_tab_read_only_enabled: false
  bot_user:
    display_name: memnos
    always_online: false
  slash_commands:
    - command: /memnos
      url: https://relay.memnos.net/slack/commands
      description: Query memnos and your agents
      usage_hint: "status | ask <question> | remember <text> | channels | help"
      should_escape: false
oauth_config:
  redirect_urls:
    - https://relay.memnos.net/slack/callback
  scopes:
    bot:
      - app_mentions:read
      - channels:history
      - channels:join
      - channels:manage
      - channels:read
      - chat:write
      - commands
      - groups:history
      - groups:read
      - groups:write
      - im:history
      - im:read
      - im:write
      - users:read
settings:
  event_subscriptions:
    request_url: https://relay.memnos.net/slack/events
    bot_events:
      - app_mention
      - message.channels
      - message.groups
      - message.im
  org_deploy_enabled: false
  socket_mode_enabled: false
  token_rotation_enabled: false
```

## Test

```sh
npm test
```

To try it in the local Workers runtime, keep the local address as the Worker's own host
(otherwise it builds links for the domain in `wrangler.toml`):

```sh
npx wrangler dev --port 8787 --local-upstream 127.0.0.1:8787
MEMNOS_SLACK_RELAY_URL=http://127.0.0.1:8787 memnos start
```
