# Making your own 3D VRM character (VRoid Studio)

The OpenClaw Voice widget can show a rigged 3D character (`.vrm`) instead of the painted portrait.
It animates blinking, smiles, lip-sync, head and body motion, and hair and clothing physics. This
guide recreates Lavender (see `lavender/main.png`) in VRoid Studio, which is free and slider-based, and
exports a model the widget can load.

## 1. Install
Download **VRoid Studio** (Windows/macOS) from https://vroid.com/en/studio. Choose **New → Feminine**.

## 2. Face
- **Face → Eyes:** large, soft, gently drooping outer corners. Keep the eye shape the same on both sides.
- **Eye colours (heterochromia):** open **Eyes → Iris → Edit texture**, which shows separate left and
  right iris layers. Paint the **left iris deep sapphire blue** (#2F5FD0 → #8CCBFF highlight) and the
  **right iris warm amber gold** (#C8781C → #FFD86A highlight). Add a bright specular dot to each.
- **Eyebrows:** thin, soft, a little above the eyes, light lavender-grey (#8F84B0).
- **Mouth:** small, gentle. **Skin:** fair with warm undertone (#FCE6DA). In **Face → Cheek** add soft
  pink blush (#F49BB0, ~40% opacity).

## 3. Hair (silver with a lavender sheen, wavy, shoulder length)
- Start from a long, soft preset, then shorten the back to the shoulders.
- **Front:** side-parted bangs swept to one side, with a few thin loose strands framing the cheeks.
- **Sides:** two longer wavy locks falling past the collarbone.
- **Ahoge:** add one small curled strand on top (Hair → Add hair group → a single thin strand, curled).
- **Material colour:** base #E9E4F4, shadow #B8A6DA, highlight #FFFFFF, a slight lavender gradient
  toward the tips (#C9B6EC). Turn the hair highlight up for the glossy look.
- **Waves:** in each hair group, increase *Wave* or *Curl* a little; avoid stiff straight sheets.
- **Physics (important for smoothness):** select each hair group → **Bone → Generate bones**, then set
  *Swaying* soft (stiffness low, drag medium). Front bangs a bit stiffer so they do not cover the eyes.

## 4. Outfit
- **Top:** a simple dark charcoal top (#2B2838) with a soft sweetheart neckline.
- **Shawl:** a sheer lavender chiffon overlay. Use a cardigan/jacket item set to **transparent
  lavender** (#E6DAF8, alpha ~45%). Add a lace edge in the texture if you like.
- Enable **Bone → Generate** on the shawl and hem too, so they sway.

## 5. Export (quality settings matter)
**Camera/Exporter → Export as VRM**, version **VRM 1.0**:
- **Texture atlas resolution: 2048 or 4096.** Lower values make the hair and face look blurry.
- **Reduce polygons: off** (or Hair cross-section: high). Low hair polygons cause jagged hair.
- **Reduce materials / bones:** leave at defaults.
- Fill the licence: author = you, avatar use = "Only author" or "Everyone", as you prefer.

You'll get a file like `MyCharacter.vrm`, typically 10–30 MB.

## 6. Add it to the widget
1. Copy it to `crates/hyperdeck-server/assets/www/avatar/characters/mychar3d/model.vrm`.
2. In `crates/hyperdeck-server/assets/www/widgets/voice-avatar.js`, add this to `CHARACTERS`:
   ```js
   mychar3d: { label: 'My Character', type: 'vrm', dir: 'characters/mychar3d/', model: 'model.vrm' },
   ```
3. Add `["mychar3d", "My Character"]` to the `character` choices in both `widgets.json` files.
4. Sync and rebuild: `node apps/hyperdeck-mobile/scripts/sync-www.mjs`, then the APK / Mac app.
5. In Voice settings, choose **Character → My Character**. Pick any **Background** separately.

The widget automatically uses the VRM's preset expressions: `blink`, `happy`, `relaxed`, `surprised`,
and the mouth shapes `aa`, `ih`, `ou`, `ee`, `oh`. VRoid exports all of them. It also uses the
humanoid bones (arms, spine, neck, head) and the spring-bone physics you set up in step 3.
