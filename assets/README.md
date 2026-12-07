# Assets

- `avatar.svg`: the bot's profile picture, source of truth. Made by hand for this project (a laughing speaker with a waveform smile); no third-party artwork or logos.
- `avatar.png`: 640x640 render of the SVG, ready to upload with BotFather's `/setuserpic`. Telegram crops avatars to a circle, so the important parts sit in the central circle.

Re-render after editing the SVG (needs ImageMagick):

```sh
magick -background none -density 300 assets/avatar.svg -resize 640x640 -depth 8 assets/avatar.png
```
