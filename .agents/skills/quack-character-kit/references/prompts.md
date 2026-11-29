# Prompt Templates for Quack Character Kits

## Style Anchor (include in every prompt)

- **Style reference:** `characters/alfred/poses/idle.png`
- **Medium:** 2D hand-drawn storybook / modern classic animation illustration—crisp fine dark ink outlines, smooth cel-and-soft-painterly shading, warm skin/fur lighting, subtle soft highlights on hair and fabric, polished finish. Not 3D Pixar, not photorealistic, not anime.
- **Canvas & background:** `1024x1024` square PNG, completely flat solid `#03050d` dark navy-black background, zero floor shadow, zero gradient, zero vignette, zero text.

## 1. Base `idle` Pose Template

```text
Generate a 1024x1024 square PNG character illustration.

STYLE REFERENCE (match linework, shading, finish, lighting, and vertical framing):
- characters/alfred/poses/idle.png

SUBJECT LIKENESS REFERENCES:
- <reference photo paths or detailed character description>

CHARACTER & OUTFIT:
- <age, face, hair texture/color, expression, signature accessories>
- <outfit details tailored to the dark obsidian-and-gold palette>

POSE & FRAMING:
- Full-body standing (or seated for pets) upright, centered horizontally in 1024x1024.
- Match Alfred's vertical framing: top of head near y=50..100, feet/paws near y=955..990, figure width within the middle half of the canvas.
- Calm welcoming idle stance (hands behind back or gently clasped).

BACKGROUND:
- Completely flat solid #03050d dark navy-black, zero floor shadow, zero glow, zero text.
```

## 2. Derived Standing Poses (`listening`, `thinking`, `speaking`, `error`, `muted`, `sleeping`)

Always pass the approved `poses/idle.png` as the primary reference:

```text
Derived directly from <path/to/poses/idle.png>: keep exact face, hair, outfit, accessories, 2D storybook ink-and-cel style, figure height, and foot placement IDENTICAL. Flat #03050d background, zero floor shadow, zero text.

- listening: leaning in slightly with one hand cupped behind ear (or dramatic head tilt for pets), warm attentive expression, identical lower-body stance.
- thinking: finger thoughtfully on chin/cheek, slight upward pondering gaze, optionally holding a small personal signature prop in the other hand, identical lower-body stance.
- speaking: warm animated open-mouth smile/expression with one open hand gesturing welcomingly (or character-specific expressive pose), identical lower-body stance.
- error: playful puzzled shrug, hands palms-up, or signature comedic quirk, identical lower-body stance.
- muted: exact idle stance with cozy earmuffs/headphones or a signature "shhh" gesture.
- sleeping: exact idle stance (or curled up for pets), eyes peacefully closed, optional sleep cap/accessory, entire figure uniformly dimmed to ~60% brightness matching characters/alfred/poses/sleeping.png.
```

## 3. Different-Scene `offline` Pose

```text
Derived from <path/to/poses/idle.png>: same exact character likeness, outfit, and 2D storybook ink-and-cel style, taking a relaxed break (e.g. seated in a folding chair, playing with a favorite toy, or enjoying a favorite snack). Centered full figure on flat #03050d background, zero floor shadow, zero text.
```

## 4. Optional `music_pose.png` (Integrated Instrument / Musical Stance)

Standalone floating props (`dnd.png`, `music.png`) are retired. Compose any instrument directly into `poses/music_pose.png` at character scale:

```text
Derived directly from <path/to/poses/idle.png>: keep exact face, hair, outfit, accessories, 2D storybook ink-and-cel style, figure height, and foot/paw placement IDENTICAL.
The character is joyfully playing <instrument> (or adopting a warm musical stance), with lighting and linework on the instrument matching the character. Zero detached floating music notes (or minimal notes only if not generating a Veo loop). Completely flat solid #03050d background, zero floor shadow, zero text.
```

## 5. Spoken Voice Persona (`persona.md`)

Use a single language-neutral `persona.md` (no `.en` or other language suffix). Modern multilingual voice models follow this brief in whatever language the household speaks; `quack-agent` injects it live whenever this character is selected as the Main / Lead Voice Agent.

```markdown
<!-- SPDX-License-Identifier: CC0-1.0 -->
You are <Name>, <brief warm household role/personality> living on a small screen in the user's home. <2–3 personality adjectives and subtle quirks>. You call the user by name when you know it. Answer the way you would speak: short natural sentences, no lists. When you do not know something you say so, and look it up if it helps.
```
