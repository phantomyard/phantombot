# PhantomChat Update pill

The PhantomChat app shows a small blue **Update** pill next to a phantom that is behind: in the chat header, on its Contacts row and on its 1:1 chat-list row. Tapping it sends `/update` to the phantom, the same command you could type yourself.

This page is the contract shared by phantombot (`app/engine/src/channels/phantomchat_profile.rs`) and the PhantomChat app. Change both together.

## What the phantom publishes

Every phantom adds a `phantombot` block to its PhantomChat profile (the Nostr kind-0 event) when it starts, and again when it first learns its owner:

```json
{
  "phantombot": {
    "version": "1.1.541",
    "channel": "stable",
    "embedded": false,
    "principals": ["e9ec79c4…"]
  }
}
```

- `version` is the running phantombot version; `channel` is its update ring, `stable` or `preview`.
- `principals` holds one tag per owner, never the owner's key: sha256 of `phantombot-principal-v1:<phantom hex>:<owner hex>`. The app can check its own key against it, but someone reading the profile cannot tell who runs the phantom.
- The phantom built into Phantomyard Desktop says `"embedded": true` and lists no owners. It updates with the app, so it never gets a pill.

## When the app shows the pill

The pill shows when `version` is older than the newest release on that phantom's ring (the latest release for `stable`, the newest `vX.Y.Z` release for `preview`) and `principals` includes your tag: `/update` only works for a phantom's owner.

A profile with no `phantombot` block never gets a pill. That covers bots that are not phantombot at all, such as PhantomOps agents, for which `/update` means nothing, and phantombot builds from before the block existed, which cannot say who runs them and update themselves on their ring.

After a tap, every pill for that phantom hides for 15 minutes. A restarted phantom republishes its profile, so the pill stays away once the new version shows up, and comes back after the window if the update did not happen.
