# Keep release tracks

[Documentation](../README.md) · [Publishers](README.md)

A track is one catalog lineage of a publisher, kept in its own repository. A
repository that never branched publishes `rolling`. To start a supported
release, branch a new repository from a published catalog:

```sh
cps repo branch --repo /srv/cps/canopa-2027 --from /srv/cps/canopa \
    --catalog "$(cat /srv/cps/canopa/current)" --track 2027 --key catalog.der
```

CPS copies the publisher's trust root history and every object the catalog
reaches (hard links where it can), then signs a successor of that catalog
naming the track as the new repository's first catalog. The track starts with
exactly the source's packages, under the same package IDs and build evidence,
so nothing is rebuilt. Every later publication, withdrawal, obsoletion, rename,
and profile update in the new repository applies to that track alone, and
successor catalogs can never change their track. If the source catalog
requires a publishing policy, put `publish-policy.kdl` in the new repository
before branching; it is the only file the new repository may already hold.

Two rules keep tracks safe to move between, and CPS checks neither across
repositories, so your release process must:

- One package ID is one package in every track. Give packages a track changes
  a version of their own, such as revision `1.4.0-2.2027.1` for a fix on top
  of `1.4.0-2`; it sorts above the base and below the next rolling revision.
- Fix the newest track first. A fix published to `2027` must already have a
  higher version in every newer track and in `rolling`, or a client moving
  forward would go back to the unfixed package. `cps publisher set-track`
  lists such packages and stops.

When a track's support ends, mark its end of life and name the track clients
should move to:

```sh
cps repo end-of-life --repo /srv/cps/canopa-2027 --key catalog.der \
    --base "$(cat /srv/cps/canopa-2027/current)" --successor 2029
```

Clients report it in `cps upgrade --check` and `cps status`. The track can
still publish fixes, and every later catalog keeps the mark and its
successor. Each track has its own mirror and release flow; see
[Follow a release track](../client/publishers.md#follow-a-release-track) for
the client side.
