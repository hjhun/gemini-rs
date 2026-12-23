#!/bin/bash
# Adds .deb packages to a signed apt repository and rebuilds its index.
#
#   update-repo.sh REPO_DIR DEB...
#
# Layout (served as is, e.g. by GitHub Pages):
#   pool/main/g/gemini-rs/*.deb
#   dists/stable/{Release,InRelease,Release.gpg}
#   dists/stable/main/binary-{amd64,arm64}/Packages{,.gz}
#   gemini-rs.gpg (binary public key for signed-by), gemini-rs.asc (armored)
#
# Signs with the default secret key of the current gpg keyring, or with
# APT_KEY_ID when set. Needs apt-ftparchive (apt-utils) and gpg.
set -euo pipefail

repo=${1:?repository directory}
shift
[ $# -gt 0 ] || { echo "no packages given" >&2; exit 2; }
command -v apt-ftparchive >/dev/null || { echo "apt-ftparchive missing (apt-utils)" >&2; exit 2; }

archs="amd64 arm64"
suite=stable
pool=pool/main/g/gemini-rs
key=(${APT_KEY_ID:+--local-user "$APT_KEY_ID"})
exported=(${APT_KEY_ID:+"$APT_KEY_ID"})

mkdir -p "$repo/$pool"
for deb in "$@"; do
    name=$(dpkg-deb -f "$deb" Package)
    [ "$name" = gemini-rs ] || { echo "$deb: not a gemini-rs package" >&2; exit 2; }
    install -m 0644 "$deb" "$repo/$pool/"
done

cd "$repo"
for arch in $archs; do
    dir=dists/$suite/main/binary-$arch
    mkdir -p "$dir"
    apt-ftparchive --arch "$arch" packages pool > "$dir/Packages"
    gzip -9nkf "$dir/Packages"
done
apt-ftparchive \
    -o APT::FTPArchive::Release::Origin=gemini-rs \
    -o APT::FTPArchive::Release::Label=gemini-rs \
    -o APT::FTPArchive::Release::Suite=$suite \
    -o APT::FTPArchive::Release::Codename=$suite \
    -o APT::FTPArchive::Release::Architectures="$archs" \
    -o APT::FTPArchive::Release::Components=main \
    release dists/$suite > Release.tmp
mv Release.tmp dists/$suite/Release
rm -f dists/$suite/InRelease dists/$suite/Release.gpg
gpg --batch --yes "${key[@]}" --clearsign -o dists/$suite/InRelease dists/$suite/Release
gpg --batch --yes "${key[@]}" -abs -o dists/$suite/Release.gpg dists/$suite/Release
gpg --batch --yes -o gemini-rs.gpg --export "${exported[@]}"
gpg --batch --yes -o gemini-rs.asc --armor --export "${exported[@]}"
touch .nojekyll
echo "apt repository updated: $(ls "$pool" | wc -l) packages"