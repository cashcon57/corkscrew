# Corkscrew — Game Support & Compatibility Report

**Auto-generated:** December 26, 2026
**Source:** NexusMods API (`/v1/games`) — 6,212 games indexed

---

## Executive Summary

- **85 games supported** in registry
  - 2 Full (load order, LOOT, script extenders, tools)
  - 1 Enhanced (dedicated plugin with game-specific features)
  - 82 Standard (auto-detect, install, deploy, collections)
- **144 high-potential games** NOT in registry (500+ mods on NexusMods)
- **832,090 total mods** covered by supported games
- **278,938 total mods** in unsupported gap games

---

## Full Support

| Game | Mods | Load Order | Script Ext | Tools | Wine | Notes |
|------|------|------------|------------|-------|------|-------|
| Skyrim Special Edition | 148,652 | ✅ LOOT | ✅ SKSE | ✅ | Excellent | Full — LOOT, SKSE, crash logs, Engine Fixes, Wabbajack |
| Fallout 4 | 79,402 | ✅ LOOT | 🟡 F4SE | ✅ | Excellent | Full — LOOT, dedicated plugin |

## Enhanced Support

| Game | Mods | Plugin Features | Wine |
|------|------|----------------|------|
| Hogwarts Legacy | 1,575 | Enhanced — UE4SS auto-install, PAK merger, Lua routing, deploy hooks | Good |

## Standard Support (Generic Pipeline)

These games are auto-detected and use the generic mod install/deploy pipeline.
Collections work via NexusMods `game_domain`.

| # | Game | Mods | Script Ext | Framework Needed | Wine | Stores |
|---|------|------|------------|-----------------|------|--------|
| 1 | Skyrim VR | 148,652 | — | — | Unknown | Steam |
| 2 | Fallout 4 VR | 79,402 | — | — | Excellent | Steam |
| 3 | Skyrim | 73,313 | — | — | Excellent | Steam |
| 4 | Fallout: New Vegas | 43,045 | NVSE | — | Excellent | Steam, GOG, Epic |
| 5 | Stardew Valley | 36,831 | — | SMAPI | Excellent | Steam, GOG |
| 6 | The Elder Scrolls IV: Oblivion | 33,733 | OBSE | — | Excellent | Steam, GOG |
| 7 | Cyberpunk 2077 | 29,423 | — | REDmod / red4ext | Good | Steam, GOG |
| 8 | Baldur's Gate 3 | 21,412 | — | BG3 Mod Manager, PAK format | Good | Steam, GOG |
| 9 | Fallout 3 | 17,359 | FOSE | — | Excellent | Steam, GOG, Epic |
| 10 | Morrowind | 16,983 | MWSE | — | Excellent | Steam, GOG |
| 11 | Starfield | 14,469 | SFSE | — | Good | Steam |
| 12 | The Witcher 3 | 11,355 | — | Script Merger | Excellent | Steam, GOG, Epic |
| 13 | 7 Days to Die | 10,468 | — | — | Unknown | Steam |
| 14 | Blade & Sorcery | 9,398 | — | — | Unknown | Steam |
| 15 | Monster Hunter: World | 6,778 | — | Stracker's Loader | Good | Steam |
| 16 | The Sims 4 | 5,907 | — | — | Unknown | Steam |
| 17 | Dragon Age: Origins | 4,158 | — | — | Unknown | Steam |
| 18 | No Man's Sky | 3,184 | — | — | Good | Steam |
| 19 | Sekiro | 2,092 | — | — | Good | Steam |
| 20 | Mount & Blade | 2,050 | — | — | Unknown | Steam |
| 21 | X4: Foundations | 1,968 | — | — | Unknown | Steam, GOG |
| 22 | War Thunder | 1,875 | — | — | Problematic | Steam |
| 23 | Darkest Dungeon | 1,827 | — | — | Unknown | Steam, GOG, Epic |
| 24 | Kingdom Come: Deliverance | 1,823 | — | — | Excellent | Steam, Epic |
| 25 | Kenshi | 1,820 | — | — | Unknown | Steam |
| 26 | Dragon Age 2 | 1,585 | — | — | Unknown | Steam |
| 27 | Dark Souls | 1,535 | — | DSFix / DSDPT | Excellent | Steam |
| 28 | Dark Souls II | 1,496 | — | — | Excellent | Steam |
| 29 | Mount & Blade: Warband | 1,468 | — | — | Unknown | Steam |
| 30 | Daggerfall Unity | 1,139 | — | — | Unknown | - |
| 31 | Dragon's Dogma | 920 | — | — | Unknown | Steam |
| 32 | Pathfinder: Wrath of the Righteous | 915 | — | — | Unknown | Steam, GOG |
| 33 | Starbound | 863 | — | — | Unknown | Steam |
| 34 | Star Wars: Knights of the Old Republic | 749 | — | — | Unknown | Steam, GOG |
| 35 | Code Vein | 746 | — | — | Unknown | Steam |
| 36 | XCOM 2 | 706 | — | — | Unknown | Steam, GOG |
| 37 | XCOM 2: War of the Chosen | 706 | — | — | Unknown | Steam, GOG |
| 38 | RimWorld | 676 | — | — | Unknown | Steam |
| 39 | The Witcher 2 | 670 | — | — | Unknown | Steam |
| 40 | World Of Tanks | 660 | — | — | Unknown | - |
| 41 | Microsoft Flight Simulator | 543 | — | — | Unknown | Steam |
| 42 | The Witcher | 534 | — | — | Unknown | Steam |
| 43 | Neverwinter Nights 2 | 523 | — | — | Unknown | - |
| 44 | BattleTech | 515 | — | — | Unknown | Steam |
| 45 | Divinity: Original Sin 2 - Definitive Edition | 476 | — | — | Unknown | Steam |
| 46 | Star Wars: Knights of the Old Republic II - The Sith Lords | 460 | — | — | Unknown | Steam, GOG |
| 47 | State of Decay | 451 | — | — | Unknown | Steam |
| 48 | Pathfinder: Kingmaker | 379 | — | — | Unknown | Steam |
| 49 | Divinity: Original Sin 2 - Original Edition | 365 | — | — | Unknown | Steam |
| 50 | Vampire the Masquerade: Bloodlines | 363 | — | — | Unknown | Steam, GOG |
| 51 | Legend of Grimrock | 325 | — | — | Unknown | Steam |
| 52 | X Rebirth | 303 | — | — | Unknown | Steam |
| 53 | Enderal | 266 | — | — | Unknown | Steam |
| 54 | Spyro Reignited Trilogy | 265 | — | — | Unknown | Steam |
| 55 | Grim Dawn | 252 | — | — | Unknown | Steam |
| 56 | The Sims 3 | 231 | — | — | Unknown | Steam |
| 57 | Total War: Three Kingdoms | 209 | — | — | Unknown | Steam, GOG, Epic |
| 58 | A Hat in Time | 201 | — | — | Unknown | Steam |
| 59 | Bloodstained: Ritual of the Night | 195 | — | — | Unknown | Steam, Epic |
| 60 | The Elder Scrolls Online | 194 | — | — | Unknown | Steam |
| 61 | GreedFall | 180 | — | — | Unknown | Steam |
| 62 | Elex | 157 | — | — | Unknown | Steam |
| 63 | Galactic Civilizations III | 131 | — | — | Unknown | Steam, GOG |
| 64 | Shadowrun Returns | 118 | — | — | Unknown | Steam |
| 65 | Conan Exiles | 99 | — | — | Unknown | Steam |
| 66 | Surviving Mars | 94 | — | — | Unknown | Steam |
| 67 | Nehrim: At Fate's Edge | 81 | — | — | Unknown | Steam |
| 68 | Team Fortress 2 | 80 | — | — | Unknown | Steam |
| 69 | Wolcen: Lords Of Mayhem | 73 | — | — | Unknown | Steam |
| 70 | Mount & Blade: With Fire and Sword | 55 | — | — | Unknown | Steam |
| 71 | Torchlight II | 54 | — | — | Unknown | Steam, GOG |
| 72 | Factorio | 33 | — | — | Unknown | Steam |
| 73 | Kerbal Space Program | 25 | — | — | Unknown | Steam |
| 74 | Oxygen Not Included | 22 | — | — | Unknown | Steam |
| 75 | Dawn of Man | 20 | — | — | Unknown | Steam, GOG |
| 76 | Prison Architect | 15 | — | — | Unknown | Steam |
| 77 | Untitled Goose Game | 9 | — | — | Unknown | - |
| 78 | Garden Paws | 3 | — | — | Unknown | Steam |
| 79 | Neverwinter Nights: Enhanced Edition | 1 | — | — | Unknown | Steam |
| 80 | Breaking Wheel | 1 | — | — | Unknown | Steam |
| 81 | Neverwinter Nights | 1 | — | — | Unknown | - |
| 82 | Halo: The Master Chief Collection | 0 | — | — | Unknown | Steam |

---

## Gap Analysis — Unsupported Games by Impact

These games are in the NexusMods top tier but have **no Corkscrew registry entry**.
Adding a registry entry enables: detection, mod install, deployment, collections, profiles.

| # | Game | Mods | Domain | Framework | Effort | Priority |
|---|------|------|--------|-----------|--------|----------|
| 1 | Helldivers 2 | 14,572 | [helldivers2](https://www.nexusmods.com/helldivers2) | File replacement | Low | 🔴 High |
| 2 | Marvel Rivals | 11,174 | [marvelrivals](https://www.nexusmods.com/marvelrivals) | File replacement | Low | 🔴 High |
| 3 | Mount & Blade II: Bannerlord | 10,762 | [mountandblade2bannerlord](https://www.nexusmods.com/mountandblade2bannerlord) | Module system | Medium | 🔴 High |
| 4 | Star Wars: Battlefront II (2017) | 10,015 | [starwarsbattlefront22017](https://www.nexusmods.com/starwarsbattlefront22017) | Frosty Mod Manager | Medium | 🔴 High |
| 5 | Elden Ring | 8,225 | [eldenring](https://www.nexusmods.com/eldenring) | ModEngine2, EAC considerations | Medium | 🔴 High |
| 6 | Red Dead Redemption 2 | 7,086 | [reddeadredemption2](https://www.nexusmods.com/reddeadredemption2) | Script Hook | Medium | 🔴 High |
| 7 | Resident Evil 4 (2023) | 6,286 | [residentevil42023](https://www.nexusmods.com/residentevil42023) | REFramework / Fluffy Manager | Medium | 🔴 High |
| 8 | Ready or Not | 5,890 | [readyornot](https://www.nexusmods.com/readyornot) | File replacement | Low | 🔴 High |
| 9 | My Summer Car | 5,698 | [mysummercar](https://www.nexusmods.com/mysummercar) | MSCLoader | Medium | 🔴 High |
| 10 | Marvel's Spider-Man Remastered | 4,557 | [marvelsspidermanremastered](https://www.nexusmods.com/marvelsspidermanremastered) | File replacement | Low | 🟡 Medium |
| 11 | Oblivion Remastered | 4,481 | [oblivionremastered](https://www.nexusmods.com/oblivionremastered) | File replacement | Low | 🟡 Medium |
| 12 | Monster Hunter Wilds | 4,377 | [monsterhunterwilds](https://www.nexusmods.com/monsterhunterwilds) | File replacement | Low | 🟡 Medium |
| 13 | Palworld | 4,121 | [palworld](https://www.nexusmods.com/palworld) | UE4SS / BepInEx | Medium | 🟡 Medium |
| 14 | Devil May Cry 5 | 3,787 | [devilmaycry5](https://www.nexusmods.com/devilmaycry5) | REFramework | Medium | 🟡 Medium |
| 15 | Valheim | 3,732 | [valheim](https://www.nexusmods.com/valheim) | BepInEx | Medium | 🟡 Medium |
| 16 | Blade & Sorcery: Nomad | 3,606 | [bladeandsorcerynomad](https://www.nexusmods.com/bladeandsorcerynomad) | File replacement | Low | 🟡 Medium |
| 17 | Street Fighter 6 | 3,574 | [streetfighter6](https://www.nexusmods.com/streetfighter6) | REFramework | Medium | 🟡 Medium |
| 18 | Fallout 76 | 3,484 | [fallout76](https://www.nexusmods.com/fallout76) | File replacement | Low | 🟡 Medium |
| 19 | Monster Hunter Rise | 3,468 | [monsterhunterrise](https://www.nexusmods.com/monsterhunterrise) | REFramework | Medium | 🟡 Medium |
| 20 | Dragon Age: Inquisition | 3,416 | [dragonageinquisition](https://www.nexusmods.com/dragonageinquisition) | Frosty Mod Manager | Medium | 🟡 Medium |
| 21 | Stellar Blade | 3,414 | [stellarblade](https://www.nexusmods.com/stellarblade) | File replacement | Low | 🟡 Medium |
| 22 | Ace Combat 7: Skies Unknown | 3,257 | [acecombat7skiesunknown](https://www.nexusmods.com/acecombat7skiesunknown) | File replacement | Low | 🟡 Medium |
| 23 | Kingdom Come: Deliverance II | 3,167 | [kingdomcomedeliverance2](https://www.nexusmods.com/kingdomcomedeliverance2) | File replacement | Low | 🟡 Medium |
| 24 | Mass Effect Legendary Edition | 2,761 | [masseffectlegendaryedition](https://www.nexusmods.com/masseffectlegendaryedition) | File replacement | Low | 🟡 Medium |
| 25 | Resident Evil Requiem | 2,684 | [residentevilrequiem](https://www.nexusmods.com/residentevilrequiem) | File replacement | Low | 🟡 Medium |
| 26 | Crimson Desert | 2,682 | [crimsondesert](https://www.nexusmods.com/crimsondesert) | File replacement | Low | 🟡 Medium |
| 27 | Guitar Hero World Tour | 2,637 | [guitarheroworldtour](https://www.nexusmods.com/guitarheroworldtour) | File replacement | Low | 🟡 Medium |
| 28 | Batman: Arkham Knight | 2,601 | [batmanarkhamknight](https://www.nexusmods.com/batmanarkhamknight) | File replacement | Low | 🟡 Medium |
| 29 | Dragon Age: The Veilguard | 2,599 | [dragonagetheveilguard](https://www.nexusmods.com/dragonagetheveilguard) | Frosty Mod Manager | Medium | 🟡 Medium |
| 30 | S.T.A.L.K.E.R. 2: Heart of Chornobyl | 2,443 | [stalker2heartofchornobyl](https://www.nexusmods.com/stalker2heartofchornobyl) | File replacement | Low | 🟡 Medium |
| 31 | Jurassic World Evolution 2 | 2,382 | [jurassicworldevolution2](https://www.nexusmods.com/jurassicworldevolution2) | File replacement | Low | 🟡 Medium |
| 32 | Subnautica | 2,360 | [subnautica](https://www.nexusmods.com/subnautica) | BepInEx / QMods | Medium | 🟡 Medium |
| 33 | My Winter Car | 2,273 | [mywintercar](https://www.nexusmods.com/mywintercar) | MSCLoader | Medium | 🟡 Medium |
| 34 | Resident Evil 2 (2019) | 2,269 | [residentevil22019](https://www.nexusmods.com/residentevil22019) | REFramework | Medium | 🟡 Medium |
| 35 | Marvel's Spider-Man 2 | 2,254 | [marvelsspiderman2](https://www.nexusmods.com/marvelsspiderman2) | File replacement | Low | 🟡 Medium |
| 36 | Final Fantasy VII Rebirth | 2,247 | [finalfantasy7rebirth](https://www.nexusmods.com/finalfantasy7rebirth) | File replacement | Low | 🟡 Medium |
| 37 | Avatar: Frontiers of Pandora | 2,227 | [avatarfrontiersofpandora](https://www.nexusmods.com/avatarfrontiersofpandora) | File replacement | Low | 🟡 Medium |
| 38 | Dragon's Dogma 2 | 2,208 | [dragonsdogma2](https://www.nexusmods.com/dragonsdogma2) | File replacement | Low | 🟡 Medium |
| 39 | Kingdom Hearts III | 2,136 | [kingdomhearts3](https://www.nexusmods.com/kingdomhearts3) | File replacement | Low | 🟡 Medium |
| 40 | Metal Gear Solid V: The Phantom Pain | 2,073 | [metalgearsolidvtpp](https://www.nexusmods.com/metalgearsolidvtpp) | File replacement | Low | 🟡 Medium |

---

## Priority Recommendations

### Highest Impact (3,000+ mods, not yet supported)

- **Helldivers 2** (14,572 mods)
- **Marvel Rivals** (11,174 mods)
- **Mount & Blade II: Bannerlord** (10,762 mods) — requires Module system
- **Star Wars: Battlefront II (2017)** (10,015 mods) — requires Frosty Mod Manager
- **Elden Ring** (8,225 mods) — requires ModEngine2, EAC considerations
- **Red Dead Redemption 2** (7,086 mods) — requires Script Hook
- **Resident Evil 4 (2023)** (6,286 mods) — requires REFramework / Fluffy Manager
- **Ready or Not** (5,890 mods)
- **My Summer Car** (5,698 mods) — requires MSCLoader
- **Marvel's Spider-Man Remastered** (4,557 mods)
- **Oblivion Remastered** (4,481 mods)
- **Monster Hunter Wilds** (4,377 mods)
- **Palworld** (4,121 mods) — requires UE4SS / BepInEx
- **Devil May Cry 5** (3,787 mods) — requires REFramework
- **Valheim** (3,732 mods) — requires BepInEx
- **Blade & Sorcery: Nomad** (3,606 mods)
- **Street Fighter 6** (3,574 mods) — requires REFramework
- **Fallout 76** (3,484 mods)
- **Monster Hunter Rise** (3,468 mods) — requires REFramework
- **Dragon Age: Inquisition** (3,416 mods) — requires Frosty Mod Manager
- **Stellar Blade** (3,414 mods)
- **Ace Combat 7: Skies Unknown** (3,257 mods)
- **Kingdom Come: Deliverance II** (3,167 mods)

### Quick Wins (1,000+ mods, simple file replacement, no framework needed)

- **Helldivers 2** (14,572 mods)
- **Marvel Rivals** (11,174 mods)
- **Ready or Not** (5,890 mods)
- **Marvel's Spider-Man Remastered** (4,557 mods)
- **Oblivion Remastered** (4,481 mods)
- **Monster Hunter Wilds** (4,377 mods)
- **Blade & Sorcery: Nomad** (3,606 mods)
- **Fallout 76** (3,484 mods)
- **Stellar Blade** (3,414 mods)
- **Ace Combat 7: Skies Unknown** (3,257 mods)
- **Kingdom Come: Deliverance II** (3,167 mods)
- **Mass Effect Legendary Edition** (2,761 mods)
- **Resident Evil Requiem** (2,684 mods)
- **Crimson Desert** (2,682 mods)
- **Guitar Hero World Tour** (2,637 mods)

---

## Script Extender Status

| Game | Extender | Auto-Install | Status |
|------|----------|-------------|--------|
| Fallout 3 | FOSE | ❌ | ❌ Manual only |
| Fallout 4 | F4SE | ❌ | ❌ Manual only |
| Fallout: New Vegas | NVSE | ❌ | ❌ Manual only |
| Morrowind | MWSE | ❌ | ❌ Manual only |
| The Elder Scrolls IV: Oblivion | OBSE | ❌ | ❌ Manual only |
| Skyrim Special Edition | SKSE | ✅ | ✅ Implemented |
| Starfield | SFSE | ❌ | ❌ Manual only |

---

## Wine/CrossOver Compatibility

**🟢 Excellent:** Skyrim Special Edition, Skyrim, Fallout 4, Fallout: New Vegas, The Elder Scrolls IV: Oblivion, Fallout 3, Morrowind, The Witcher 3, Dark Souls, Dark Souls II, darksouls3, Kingdom Come: Deliverance, Stardew Valley

**🟡 Good:** Cyberpunk 2077, eldenring, Hogwarts Legacy, Baldur's Gate 3, residentevil42023, residentevil22019, Monster Hunter: World, No Man's Sky, Sekiro, Starfield

**🔴 Problematic:** helldivers2, fallout76, War Thunder, finalfantasy14

---

*This report is auto-generated daily by `scripts/update-game-stats.py`.*
*Data source: NexusMods API. Registry: `src-tauri/data/vortex_game_registry.json`.*