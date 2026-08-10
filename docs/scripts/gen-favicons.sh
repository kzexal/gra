#!/bin/sh
# Regenerate favicons from the SVG sources (docs/public/*.svg).
# Requires librsvg (rsvg-convert) and ImageMagick:
#   brew install librsvg imagemagick
set -e
cd "$(dirname "$0")/../public"

cp logo.svg favicon.svg

# Simplified mark for small sizes: gradient tile + paper plane
rsvg-convert -w 16  -h 16  -b none favicon-mark.svg -o /tmp/gra-f16.png
rsvg-convert -w 32  -h 32  -b none favicon-mark.svg -o /tmp/gra-f32.png
rsvg-convert -w 48  -h 48  -b none favicon-mark.svg -o /tmp/gra-f48.png
rsvg-convert -w 192 -h 192 -b none favicon-mark.svg -o favicon.png
rsvg-convert -w 512 -h 512 -b none favicon-mark.svg -o apple-touch-icon.png

magick /tmp/gra-f16.png /tmp/gra-f32.png /tmp/gra-f48.png favicon.ico
rm -f /tmp/gra-f16.png /tmp/gra-f32.png /tmp/gra-f48.png

echo "favicons regenerated:"
ls -la favicon.svg favicon.ico favicon.png apple-touch-icon.png
