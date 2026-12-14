# Changelog

## 0.4.0

- `toaba functions deploy --channel` builds a functions project with `dotnet publish`, or takes a folder `dotnet publish` wrote or a zip of it, deploys it to the channel, and waits until it is live. It lists the functions added and removed, times each step, and does nothing when the channel already serves the same build.
- `toaba functions status` shows a row for each of the app's channels: the functions serving it, when they were deployed, its instances, and a deploy that failed or is under way. `--channel` shows one channel in detail, with the functions before them.
- `toaba functions rollback --channel` deploys a channel's previous functions again.
- `toaba functions promote` deploys the functions serving one channel to another, `main` by default.
- `toaba functions delete --channel` removes a channel's functions, so its calls run `main`'s.
- `toaba game-data generate` generates from the bookmark channel `main` serves when `--bookmark` isn't given, instead of one named `production`.

## 0.3.1

- Calls the management API at manage.toaba.io, where Toaba now serves it; 0.2.0 and 0.3.0 can't reach it.

## 0.3.0

- `toaba game-data generate` writes the code generated from a bookmark's game data, for CI.
- `toaba assets bucket list` shows each bucket's limits on file size and type.
- `toaba assets sync` checks the bucket's limits before uploading and lists the files they refuse.
- `toaba assets promote` names the files the target bucket's limits refuse.
- `toaba assets branch sync --from` gives a new branch its base's limits, and checks the base's release against them.
- A branch of a private bucket is private.
- Lists end when the API sends an empty page token.

## 0.2.0

`toaba assets sync` and `toaba assets branch sync` keep the files that are in the bucket but not in
the folder. Pass `--delete` to remove them, so the bucket matches the folder exactly, as 0.1.0 always
did.

A Unity Addressables content update needs this. In groups with **Prevent Updates**, the new catalog
still loads unchanged assets from the earlier build's bundles, and the update build doesn't write
those bundles again. Synced from a clean folder, as in CI, 0.1.0 removed them, and the new release
was missing bundles its catalog needs.

The plan counts the files that stay, such as `2 only in the bucket`, and `-o json` lists them under
`kept`.

There are no macOS builds for now: GitHub's Apple-silicon runners were too often unavailable to
finish a release. On a Mac, build from source with
`cargo install --locked --git https://github.com/toaba-io/toaba-cli`.

## 0.1.0

The first release: log in, choose an app, sync a folder into a bucket, cut releases, point tags at
them, promote a release from one bucket to another, and give each branch or pull request its own
bucket.
