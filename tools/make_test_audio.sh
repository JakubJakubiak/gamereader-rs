#!/bin/sh
# macOS: generate old-GameReader-style audio library (output1 (N).wav) from testdata/dialogi.txt
set -e
cd "$(dirname "$0")/../testdata"
mkdir -p audio
i=0
while IFS= read -r line; do
  i=$((i+1))
  [ -n "$line" ] && say -v Zosia -o "audio/output1 ($i).wav" --data-format=LEI16@22050 "$line"
done < dialogi.txt
echo "ok: $(ls audio | wc -l) plików"
