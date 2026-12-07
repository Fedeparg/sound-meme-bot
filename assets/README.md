# Assets

- `avatar.svg`: the bot's profile picture, source of truth. Made by hand for this project (a laughing speaker with a waveform smile); no third-party artwork or logos.
- `avatar.png`: 640x640 render of the SVG, ready to upload with BotFather's `/setuserpic`. Telegram crops avatars to a circle, so the important parts sit in the central circle.
- `demo.svg`: the illustration at the top of the main README (send a clip, search it with `@BruhBoxBot`, tap to send). Drawn as plain SVG shapes in the avatar's colours; the chat names and messages are made up.
- `badges/*.svg`: the "made with Rust", "Telegram bot" and "self-hosted Docker" badges in the main README. Kept here instead of loaded from shields.io, which sometimes fails to serve them.
- `try-it.svg`: the "Try it: @BruhBoxBot" button in the main README, linking to the bot.

Re-render after editing the SVG (needs ImageMagick):

```sh
magick -background none -density 300 assets/avatar.svg -resize 640x640 -depth 8 assets/avatar.png
```
