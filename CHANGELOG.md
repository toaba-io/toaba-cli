# Changelog

## Unreleased

- `toaba game-data generate` counts collectibles and offers, and says when a type becomes one.

## 0.7.1

- `toaba functions` help and output speak of function invocations.

## 0.7.0

- `toaba game-data generate` and `download` use your login instead of the app's publishable key.
- Older CLI versions can no longer generate or download game data.

## 0.6.0

- `toaba game-data generate` says what the generated code holds and what changed.

## 0.5.0

- `toaba functions invoke` runs a function as a player and prints its answer and logs.
- `toaba functions logs --since` shows a channel's past calls, and `--until` ends the range.
- `toaba functions logs` and `dev` tag a developer's calls `manual`.
- `toaba functions logs` says when a channel has had no calls yet.

## 0.4.1

- No command's output starts with an empty line.
- `toaba game-data download` fetches nothing when the folder is up to date.

## 0.4.0

- `toaba functions deploy` builds a functions project itself and deploys it to a channel.
- `toaba functions dev` deploys a project on every save and prints the channel's calls and logs.
- `toaba functions logs` streams a channel's calls and log lines.
- `toaba functions status` lists every channel; `--channel` shows one in detail.
- `toaba functions rollback`, `promote` and `delete` manage a channel's functions.
- `deploy`, `dev`, `logs`, `rollback` and `delete` require `--channel`.
- `toaba game-data generate` defaults to the bookmark channel `main` serves.
- `toaba game-data download` writes the game data a channel serves into a folder, for tests.
- `toaba game-data generate` and `download` take `--channel`.
- `toaba game-data generate` deletes only `.g.cs` files directly in its folder.
- A long-running command renews its login.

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
