#!/bin/sh
# Keep the archived source intact. Only the pager resize synchronization
# changes in the temporary copy executed by both native desktop gates.
set -eu
patch_file=$(realpath "$(dirname "$0")/native-alternate-less-ready.patch")
cd "$1"
echo 'eb42f3a7d281164282852d6d9fb9f55c13862e7777106932bdd93cdfde346e7e  in_window.py' | sha256sum -c -
patch --batch --fuzz=0 --forward -o in_window_ember.py in_window.py < "$patch_file"
echo 'ae5c04dacefffd8114b52ffee723f678c4497af28fab62f305cab3b84fe48243  in_window_ember.py' | sha256sum -c -
