#!/bin/sh
# Run from the repository root. Pass a TrueType font and a TrueType collection.
set -eu
ttf="$1"
ttc="$2"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
cat >"$tmp/track.ass" <<'ASS'
[Script Info]
ScriptType: v4.00+
PlayResX: 640
PlayResY: 360
[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Noto Sans CJK SC,32,&H00FFFFFF,&H0000FFFF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,1,0,2,8,8,12,1
[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 1,0:00:00.20,0:00:01.70,Default,,0,0,0,,{\k30}杭州,東京駅\N한국어
Dialogue: 2,0:00:01.00,0:00:02.50,Default,,0,0,0,,{\fnDejaVu Sans\move(70,60,220,60)}Latin
Dialogue: 3,0:00:02.50,0:00:03.00,Default,,0,0,0,,{\an7\pos(30,30)\p1}m 0 0 l 50 0 50 20 0 20{\p0}
ASS
printf '1\n00:00:00,000 --> 00:00:02,000\nOther track\n\n' > "$tmp/other.srt"
# A sparse over-limit input should be excluded at discovery, even with a plausible label.
dd if=/dev/zero of="$tmp/big.ttf" bs=1 count=1 seek=25165824 2>/dev/null
ffmpeg -v error -nostdin -f lavfi -i 'color=size=64x48:rate=4:duration=4' \
  -i "$tmp/other.srt" -i "$tmp/track.ass" -map 0:v -map 1:s -map 2:s -c:v ffv1 -c:s copy \
  -attach "$ttf" -metadata:s:t:0 mimetype=application/x-truetype-font -metadata:s:t:0 filename=Latin.ttf \
  -attach "$tmp/other.srt" -metadata:s:t:1 mimetype=text/plain \
  -attach "$tmp/big.ttf" -metadata:s:t:2 mimetype=font/ttf \
  -attach "$ttc" -metadata:s:t:3 mimetype=font/collection -metadata:s:t:3 filename=多言語.ttc "$tmp/movie.mkv"
ALHAZEN_MKV="$tmp/movie.mkv" ALHAZEN_TTF="$ttf" ALHAZEN_TTC="$ttc" \
  cargo test --locked --no-default-features --test subtitle -- assets::ffmpeg_round_trip --exact --ignored
