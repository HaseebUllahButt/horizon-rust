# What belongs in the mod API

The mod API is Horizon's version of Fabric API and NeoForge: general tools that any mod can build on.
It gives mods access to the game. It does not contain mods, parts of mods, or rules made for one kind of mod.

## The rule

Something belongs in the API only if all three are true:

1. **It is about the game, not about a mod.** It exposes something Minecraft has or does: blocks, items,
   entities, worlds, menus, packets, rendering, input. Describing it needs no words from a mod, such as
   "RPM", "stress", "crusher" or "recipe viewer".
2. **A mod can't already do it** with the rest of the API or an ordinary Rust library.
3. **Unrelated mods would use it.** If every example is the same kind of mod, it is that mod's feature.

A matching Fabric API, NeoForge or Paper feature is strong evidence for all three, and we copy its name and
behavior where we can. It is not an automatic pass: NeoForge has energy, and we leave energy out.

When in doubt, leave it out. Adding something later is easy. Removing it breaks mods.

## What is included

| Area | Examples |
| --- | --- |
| Registration | Blocks, items, entities, effects, menus, particles, commands, creative tabs, game rules |
| Events | Block, item, entity, player, world, chat and server events, with cancelling where it makes sense |
| World access | Read and change blocks, entities, chunks, biomes and saved data |
| World generation | Dimensions, biomes, features, structures |
| Data | Recipes, loot, tags, data packs, components, attachments, data maps |
| Networking | Mod packets and packet events |
| Client | Screens, widgets, HUD layers, models, renderers, shaders, sounds, key bindings, input |
| Mods working together | Mod-defined capabilities, services, events and transactions |
| Items and fluids | Moving them between containers, because both exist in vanilla |
| Mod basics | Settings, translations, dependencies, logging, permissions |

## What is not included

| Not in the API | Where it goes |
| --- | --- |
| Gameplay systems: rotation, energy, machines, multiblocks, ship physics | The mod, or a shared library |
| Finished features: minimap, recipe viewer, zoom, replay | An ordinary mod |
| Standards only some mods need: energy, extra equipment slots | A shared library mod |
| Shortcuts for something the API can already do | A helper in the mod, or a library |
| Calls that only work for official mods | Nowhere. Official mods use what everyone else uses |
| Maths and algorithms that need nothing from the game | A Rust library |

## Examples

| Request | Answer | Instead |
| --- | --- | --- |
| "Add belts and gears" | No | The mod codes them. Mods share a network through a capability defined in a library |
| "Add a battery API" | No | A shared energy library |
| "Add a minimap hook" | No | A HUD layer, map data and drawing |
| "Tell me when a block changes" | Yes | |
| "Let me draw a custom model in the world" | Yes | |
| "Swap the chestplate with this slot" | No | Inventory clicks |

If a mod is blocked, find the small general piece it is missing. A minimap mod that can't read map colors
quickly needs a way to read map colors, not a minimap API.

## Native and wasm

Native mods come first. They use the API for common work and mixins for anything unusual, so "only one mod
needs this" is a reason to use a mixin.

Wasm mods get the same API where it can work in the sandbox. A wasm limit can justify a general tool. It
never justifies a finished feature.

## Horizon's own extras

Extra features that aren't in vanilla become mods, with no private API. If an official mod needs something
the API lacks, it uses a mixin like any other native mod, or proposes a general tool under the rule above.

## What gets removed

| Remove | Replacement |
| --- | --- |
| Kinetic networks: `Kinetic*`, `KINETIC`, `kinetic_*_at`, `advance_angle` | The mod, or a rotation library |
| Machine recipe files: `data/<id>/horizon/machine/` | The mod's own recipe type. Only the port tool writes these files, and nothing in the game runs them |
| Energy: `ENERGY`, its item, entity and 64-bit versions, `block_energy` | A community energy library |
| Multiblock matching: `Pattern*`, `Cuboid*`, `Legend`, `CellMatcher` | A Rust library |
| Carrier mass: `carrier_mass`, `Carrier*` | The mod or a physics library |
| Recipe panel: `panel_*`, `PanelStyle`, `PanelEvent`, `RecipeView`, `RecipeWell` | The Recipes mod |
| Minimap: `minimap`, `minimap_markers` | The Minimap mod |
| Replay, recording and export: `replay_*`, `recording_*`, `recordings`, `start_export` | The Replay Studio mod, see below |
| Passages: `register_passage`, `cross_passage`, `Passage*` | A portal mod using mixins |
| Extra equipment slots: `mod_slot_changed`, `mod_slot_will_change` | A shared slot library |
| Zoom: `zoom` | The Zoom mod, using the field-of-view hooks |
| Fullbright: `fullbright`, `set_fullbright` | A mod |
| Shortcuts: `swap_chest_armor`, `player_anti_xray_active`, `set_experience_bar_pinned` | General inventory, terrain view and HUD calls |
| Swapping two world regions: `exchange_region`, `region_occupied` | The mod, using world access or mixins |
| Reading Horizon's low-detail far terrain: `client_far_surface`, `client_lod_columns` | The map mod, using a mixin |
| Official-only access: `official_extra_settings` | None |

They are deleted in one breaking release, without a deprecation period. The release waits only for the official
mods: they stop using the removed parts, and Minimap and Recipes work again as mods. Both are archived today, and
[horizon-mods#1214](https://github.com/horizon-rust/horizon-mods/issues/1214) tracks their ports. The release does
not wait for other mods or for an energy library. Its notes list every removal and its replacement.

The removals override two older rules, which are updated in the same release: [published API stays](direction.md#what-is-published-stays), and the
[lifecycle catalog](lifecycle.md) entry that protects kinetic networks.

After that release, the promise to keep published API applies again.

### Replay

The built-in Replay Studio editor is already gone, but recording, `.mcpr` files, playback and video export are
still in the game. The Replay Studio mod is a wasm mod that drives them through the replay calls. Those parts
move into the mod too, so it has to become a native mod that uses packet hooks and mixins.

## Kept on purpose

| Keep | Why |
| --- | --- |
| Shader packs | Built into the renderer. They stay in the game, with general shader calls for mods |
| Terrain views: `server_define_terrain_view`, `player_set_terrain_view` | They change which blocks a player is sent. Anti-Xray is already a mod built on them, and other server mods can hide or fake blocks with them |

## Adding something new

The proposal answers these questions:

1. What does Fabric API, NeoForge or Paper call this?
2. Why can't a mod do it today, including with a mixin?
3. Which three unrelated mods would use it?
4. Is there a smaller, more general version?

Without good answers, it belongs in a mod. [Mod-first design review](../mod-first.md) covers how approval works.
