#!/bin/sh
# Run while building the image: does the minimal ffmpeg (in /usr/local/bin) do
# everything the bot asks of it? Test inputs are made with a full ffmpeg
# ($FULL), one per kind of file people send; then every input goes through the
# bot's exact commands (src/media.rs): the ffprobe call, and the one ffmpeg run
# writing the original, the voice and the fingerprint samples, whole and cut.
# Any failure fails the build, so a broken ffmpeg never reaches the image.
set -eu
FULL=${FULL:-/opt/full/ffmpeg}
IN=/tmp/check/in
OUT=/tmp/check/out
mkdir -p "$IN" "$OUT"

mk() { # name, then the full ffmpeg's encoder arguments
  name=$1; shift
  "$FULL" -nostdin -v error -y -f lavfi -i "sine=f=440:d=6:r=44100" \
    -f lavfi -i "testsrc2=s=320x240:r=10:d=6" "$@" "$IN/$name"
}
a="-map 0:a"
mk voice.ogg    $a -ac 1 -c:a libopus -b:a 32k
mk vorbis.ogg   $a -c:a libvorbis
mk song.mp3     $a -c:a libmp3lame
mk song.m4a     $a -c:a aac
mk phone.mp4    -map 0:a -map 1:v -c:a aac -c:v libx264 -preset ultrafast
mk clip.mov     -map 0:a -map 1:v -c:a aac -c:v libx264 -preset ultrafast
mk clip.webm    -map 0:a -map 1:v -c:a libopus -c:v libvpx -deadline realtime
mk audio.mkv    $a -c:a libvorbis
mk audio.flac   $a -c:a flac
mk s16.wav      $a -c:a pcm_s16le
mk s24.wav      $a -c:a pcm_s24le
mk f32.wav      $a -c:a pcm_f32le
mk audio.aac    $a -c:a aac -f adts

fail=0
for f in "$IN"/*; do
  n=$(basename "$f")
  probe=$(ffprobe -v error -select_streams a:0 -protocol_whitelist file \
    -show_entries stream=codec_name:format=duration -of default=noprint_wrappers=1 "$f") \
    || { echo "FAIL probe $n"; fail=1; continue; }
  codec=$(echo "$probe" | sed -n 's/^codec_name=//p')
  for cut in "" "-ss 1.000 -t 2.000"; do
    # Uncompressed audio is stored as FLAC; FLAC is re-encoded when cut.
    copy="-c:a copy"
    case "$codec" in pcm_*) copy="-c:a flac" ;; esac
    if [ "$codec" = flac ] && [ -n "$cut" ]; then copy="-c:a flac"; fi
    # shellcheck disable=SC2086 # $cut and $copy are lists of arguments
    if ffmpeg -nostdin -y -v error -threads 1 -protocol_whitelist file -i "$f" \
        $cut -map 0:a:0 -vn -sn -dn $copy "$OUT/original.mka" \
        $cut -map 0:a:0 -vn -ac 1 -ar 48000 -c:a libopus -b:a 64k -f ogg "$OUT/voice.ogg" \
        $cut -map 0:a:0 -vn -ac 1 -ar 8000 -f f32le "$OUT/samples.raw" \
      && [ -s "$OUT/original.mka" ] && [ -s "$OUT/samples.raw" ] \
      && ffprobe -v error -show_entries stream=codec_name,channels,sample_rate \
           -of csv=p=0 "$OUT/voice.ogg" | grep -qx 'opus,48000,1'; then
      echo "ok   $n ($codec)${cut:+ cut}"
    else
      echo "FAIL $n ($codec)${cut:+ cut}"; fail=1
    fi
  done
done
exit $fail
