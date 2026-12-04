# 3. The node has its own Endpoint Key

Status: accepted

## Context

The seeding node used the DID key as its iroh key. Peers could derive
the node's EndpointId from the DID alone. But the node had to read the
radicle keystore, so `node start` asked for a passphrase when the
keystore was encrypted. That blocked ssh-agent, launchd and systemd
setups.

On Heartwood 2, `radicle-node` uses the DID key for its own iroh
endpoint. Two endpoints cannot share one key.

## Decision

The seeding node has its own Endpoint Key in
`~/.radicle/artifacts/iroh.key` (raw 32 bytes, mode 0600).

- The node creates the key on first start and reuses it after that.
  It replaces an invalid file and logs a warning.
- Only the node creates the key. The CLI reads it to show the seeding
  badge, and gets it from the node for Reconcile.
- The node never reads the radicle keystore. COB writes still sign with
  the DID key, through ssh-agent, in the CLI.

## Consequences

- `node start` never asks for a passphrase.
- Peers can no longer derive the EndpointId from a DID. They read it from
  the `radiroh://` Location, which already names it.
- Every Location written before this change names the DID key, so it is
  a Stale Endpoint. Users replace them with
  `rad-artifact reconcile --all-repos --prune`. In a terminal,
  `node start` runs that for them when the key is new, and Reconcile asks
  before it removes anything.
- radicle-desktop must move to its own key too, or it and the CLI node
  fight over Locations. That is tracked apart from this change.
