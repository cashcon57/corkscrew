# Corkscrew — Game Support & Compatibility Report

**Auto-generated:** December 12, 2026
**Source:** NexusMods API (`/v1/games`) — 6,090 games indexed

---

## Executive Summary

- **85 games supported** in registry
  - 2 Full (load order, LOOT, script extenders, tools)
  - 1 Enhanced (dedicated plugin with game-specific features)
  - 82 Standard (auto-detect, install, deploy, collections)
- **143 high-potential games** NOT in registry (500+ mods on NexusMods)
- **823,795 total mods** covered by supported games
- **271,597 total mods** in unsupported gap games

---

## Full Support

| Game | Mods | Load Order | Script Ext | Tools | Wine | Notes |
|------|------|------------|------------|-------|------|-------|
| Skyrim Special Edition | 146,938 | ✅ LOOT | ✅ SKSE | ✅ | Excellent | Full — LOOT, SKSE, crash logs, Engine Fixes, Wabbajack |
| Fallout 4 | 78,833 | ✅ LOOT | 🟡 F4SE | ✅ | Excellent | Full — LOOT, dedicated plugin |

## Enhanced Support

| Game | Mods | Plugin Features | Wine |
|------|------|----------------|------|
| Hogwarts Legacy | 1,565 | Enhanced — UE4SS auto-install, PAK merger, Lua routing, deploy hooks | Good |

## Standard Support (Generic Pipeline)

These games are auto-detected and use the generic mod install/deploy pipeline.
Collections work via NexusMods `game_domain`.

| # | Game | Mods | Script Ext | Framework Needed | Wine | Stores |
|---|------|------|------------|-----------------|------|--------|
| 1 | Skyrim VR | 146,938 | — | — | Unknown | Steam |
| 2 | Fallout 4 VR | 78,833 | — | — | Excellent | Steam |
| 3 | Skyrim | 73,273 | — | — | Excellent | Steam |
| 4 | Fallout: New Vegas | 42,850 | NVSE | — | Excellent | Steam, GOG, Epic |
| 5 | Stardew Valley | 36,271 | — | SMAPI | Excellent | Steam, GOG |
| 6 | The Elder Scrolls IV: Oblivion | 33,715 | OBSE | — | Excellent | Steam, GOG |
| 7 | Cyberpunk 2077 | 28,640 | — | REDmod / red4ext | Good | Steam, GOG |
| 8 | Baldur's Gate 3 | 20,774 | — | BG3 Mod Manager, PAK format | Good | Steam, GOG |
| 9 | Fallout 3 | 17,339 | FOSE | — | Excellent | Steam, GOG, Epic |
| 10 | Morrowind | 16,830 | MWSE | — | Excellent | Steam, GOG |
| 11 | Starfield | 14,330 | SFSE | — | Good | Steam |
| 12 | The Witcher 3 | 11,202 | — | Script Merger | Excellent | Steam, GOG, Epic |
| 13 | 7 Days to Die | 10,225 | — | — | Unknown | Steam |
| 14 | Blade & Sorcery | 9,243 | — | — | Unknown | Steam |
| 15 | Monster Hunter: World | 6,722 | — | Stracker's Loader | Good | Steam |
| 16 | The Sims 4 | 5,821 | — | — | Unknown | Steam |
| 17 | Dragon Age: Origins | 4,137 | — | — | Unknown | Steam |
| 18 | No Man's Sky | 3,150 | — | — | Good | Steam |
| 19 | Sekiro | 2,064 | — | — | Good | Steam |
| 20 | Mount & Blade | 2,050 | — | — | Unknown | Steam |
| 21 | X4: Foundations | 1,933 | — | — | Unknown | Steam, GOG |
| 22 | War Thunder | 1,825 | — | — | Problematic | Steam |
| 23 | Darkest Dungeon | 1,821 | — | — | Unknown | Steam, GOG, Epic |
| 24 | Kingdom Come: Deliverance | 1,802 | — | — | Excellent | Steam, Epic |
| 25 | Kenshi | 1,787 | — | — | Unknown | Steam |
| 26 | Dragon Age 2 | 1,578 | — | — | Unknown | Steam |
| 27 | Dark Souls | 1,527 | — | DSFix / DSDPT | Excellent | Steam |
| 28 | Mount & Blade: Warband | 1,464 | — | — | Unknown | Steam |
| 29 | Dark Souls II | 1,461 | — | — | Excellent | Steam |
| 30 | Daggerfall Unity | 1,128 | — | — | Unknown | - |
| 31 | Dragon's Dogma | 923 | — | — | Unknown | Steam |
| 32 | Pathfinder: Wrath of the Righteous | 888 | — | — | Unknown | Steam, GOG |
| 33 | Starbound | 859 | — | — | Unknown | Steam |
| 34 | Code Vein | 744 | — | — | Unknown | Steam |
| 35 | Star Wars: Knights of the Old Republic | 722 | — | — | Unknown | Steam, GOG |
| 36 | XCOM 2 | 704 | — | — | Unknown | Steam, GOG |
| 37 | XCOM 2: War of the Chosen | 704 | — | — | Unknown | Steam, GOG |
| 38 | The Witcher 2 | 662 | — | — | Unknown | Steam |
| 39 | RimWorld | 662 | — | — | Unknown | Steam |
| 40 | World Of Tanks | 659 | — | — | Unknown | - |
| 41 | Microsoft Flight Simulator | 542 | — | — | Unknown | Steam |
| 42 | The Witcher | 523 | — | — | Unknown | Steam |
| 43 | Neverwinter Nights 2 | 520 | — | — | Unknown | - |
| 44 | BattleTech | 514 | — | — | Unknown | Steam |
| 45 | Divinity: Original Sin 2 - Definitive Edition | 475 | — | — | Unknown | Steam |
| 46 | Star Wars: Knights of the Old Republic II - The Sith Lords | 450 | — | — | Unknown | Steam, GOG |
| 47 | State of Decay | 446 | — | — | Unknown | Steam |
| 48 | Pathfinder: Kingmaker | 370 | — | — | Unknown | Steam |
| 49 | Divinity: Original Sin 2 - Original Edition | 364 | — | — | Unknown | Steam |
| 50 | Vampire the Masquerade: Bloodlines | 353 | — | — | Unknown | Steam, GOG |
| 51 | Legend of Grimrock | 325 | — | — | Unknown | Steam |
| 52 | X Rebirth | 303 | — | — | Unknown | Steam |
| 53 | Enderal | 266 | — | — | Unknown | Steam |
| 54 | Spyro Reignited Trilogy | 253 | — | — | Unknown | Steam |
| 55 | Grim Dawn | 248 | — | — | Unknown | Steam |
| 56 | The Sims 3 | 216 | — | — | Unknown | Steam |
| 57 | Total War: Three Kingdoms | 211 | — | — | Unknown | Steam, GOG, Epic |
| 58 | A Hat in Time | 201 | — | — | Unknown | Steam |
| 59 | Bloodstained: Ritual of the Night | 195 | — | — | Unknown | Steam, Epic |
| 60 | The Elder Scrolls Online | 193 | — | — | Unknown | Steam |
| 61 | GreedFall | 180 | — | — | Unknown | Steam |
| 62 | Elex | 152 | — | — | Unknown | Steam |
| 63 | Galactic Civilizations III | 131 | — | — | Unknown | Steam, GOG |
| 64 | Shadowrun Returns | 118 | — | — | Unknown | Steam |
| 65 | Conan Exiles | 99 | — | — | Unknown | Steam |
| 66 | Surviving Mars | 94 | — | — | Unknown | Steam |
| 67 | Nehrim: At Fate's Edge | 81 | — | — | Unknown | Steam |
| 68 | Team Fortress 2 | 78 | — | — | Unknown | Steam |
| 69 | Wolcen: Lords Of Mayhem | 71 | — | — | Unknown | Steam |
| 70 | Torchlight II | 53 | — | — | Unknown | Steam, GOG |
| 71 | Mount & Blade: With Fire and Sword | 50 | — | — | Unknown | Steam |
| 72 | Factorio | 27 | — | — | Unknown | Steam |
| 73 | Kerbal Space Program | 25 | — | — | Unknown | Steam |
| 74 | Oxygen Not Included | 21 | — | — | Unknown | Steam |
| 75 | Dawn of Man | 20 | — | — | Unknown | Steam, GOG |
| 76 | Prison Architect | 16 | — | — | Unknown | Steam |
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
| 1 | Helldivers 2 | 14,045 | [helldivers2](https://www.nexusmods.com/helldivers2) | File replacement | Low | 🔴 High |
| 2 | Marvel Rivals | 10,716 | [marvelrivals](https://www.nexusmods.com/marvelrivals) | File replacement | Low | 🔴 High |
| 3 | Mount & Blade II: Bannerlord | 10,443 | [mountandblade2bannerlord](https://www.nexusmods.com/mountandblade2bannerlord) | Module system | Medium | 🔴 High |
| 4 | Star Wars: Battlefront II (2017) | 9,979 | [starwarsbattlefront22017](https://www.nexusmods.com/starwarsbattlefront22017) | Frosty Mod Manager | Medium | 🔴 High |
| 5 | Elden Ring | 8,168 | [eldenring](https://www.nexusmods.com/eldenring) | ModEngine2, EAC considerations | Medium | 🔴 High |
| 6 | Red Dead Redemption 2 | 6,902 | [reddeadredemption2](https://www.nexusmods.com/reddeadredemption2) | Script Hook | Medium | 🔴 High |
| 7 | Resident Evil 4 (2023) | 6,112 | [residentevil42023](https://www.nexusmods.com/residentevil42023) | REFramework / Fluffy Manager | Medium | 🔴 High |
| 8 | My Summer Car | 5,621 | [mysummercar](https://www.nexusmods.com/mysummercar) | MSCLoader | Medium | 🔴 High |
| 9 | Ready or Not | 5,603 | [readyornot](https://www.nexusmods.com/readyornot) | File replacement | Low | 🔴 High |
| 10 | Marvel's Spider-Man Remastered | 4,536 | [marvelsspidermanremastered](https://www.nexusmods.com/marvelsspidermanremastered) | File replacement | Low | 🟡 Medium |
| 11 | Oblivion Remastered | 4,432 | [oblivionremastered](https://www.nexusmods.com/oblivionremastered) | File replacement | Low | 🟡 Medium |
| 12 | Monster Hunter Wilds | 4,217 | [monsterhunterwilds](https://www.nexusmods.com/monsterhunterwilds) | File replacement | Low | 🟡 Medium |
| 13 | Palworld | 4,012 | [palworld](https://www.nexusmods.com/palworld) | UE4SS / BepInEx | Medium | 🟡 Medium |
| 14 | Devil May Cry 5 | 3,752 | [devilmaycry5](https://www.nexusmods.com/devilmaycry5) | REFramework | Medium | 🟡 Medium |
| 15 | Valheim | 3,636 | [valheim](https://www.nexusmods.com/valheim) | BepInEx | Medium | 🟡 Medium |
| 16 | Blade & Sorcery: Nomad | 3,493 | [bladeandsorcerynomad](https://www.nexusmods.com/bladeandsorcerynomad) | File replacement | Low | 🟡 Medium |
| 17 | Fallout 76 | 3,442 | [fallout76](https://www.nexusmods.com/fallout76) | File replacement | Low | 🟡 Medium |
| 18 | Street Fighter 6 | 3,436 | [streetfighter6](https://www.nexusmods.com/streetfighter6) | REFramework | Medium | 🟡 Medium |
| 19 | Monster Hunter Rise | 3,431 | [monsterhunterrise](https://www.nexusmods.com/monsterhunterrise) | REFramework | Medium | 🟡 Medium |
| 20 | Dragon Age: Inquisition | 3,396 | [dragonageinquisition](https://www.nexusmods.com/dragonageinquisition) | Frosty Mod Manager | Medium | 🟡 Medium |
| 21 | Stellar Blade | 3,336 | [stellarblade](https://www.nexusmods.com/stellarblade) | File replacement | Low | 🟡 Medium |
| 22 | Ace Combat 7: Skies Unknown | 3,252 | [acecombat7skiesunknown](https://www.nexusmods.com/acecombat7skiesunknown) | File replacement | Low | 🟡 Medium |
| 23 | Kingdom Come: Deliverance II | 3,111 | [kingdomcomedeliverance2](https://www.nexusmods.com/kingdomcomedeliverance2) | File replacement | Low | 🟡 Medium |
| 24 | Mass Effect Legendary Edition | 2,735 | [masseffectlegendaryedition](https://www.nexusmods.com/masseffectlegendaryedition) | File replacement | Low | 🟡 Medium |
| 25 | Guitar Hero World Tour | 2,622 | [guitarheroworldtour](https://www.nexusmods.com/guitarheroworldtour) | File replacement | Low | 🟡 Medium |
| 26 | Dragon Age: The Veilguard | 2,593 | [dragonagetheveilguard](https://www.nexusmods.com/dragonagetheveilguard) | Frosty Mod Manager | Medium | 🟡 Medium |
| 27 | Resident Evil Requiem | 2,593 | [residentevilrequiem](https://www.nexusmods.com/residentevilrequiem) | File replacement | Low | 🟡 Medium |
| 28 | Batman: Arkham Knight | 2,578 | [batmanarkhamknight](https://www.nexusmods.com/batmanarkhamknight) | File replacement | Low | 🟡 Medium |
| 29 | Crimson Desert | 2,400 | [crimsondesert](https://www.nexusmods.com/crimsondesert) | File replacement | Low | 🟡 Medium |
| 30 | Jurassic World Evolution 2 | 2,380 | [jurassicworldevolution2](https://www.nexusmods.com/jurassicworldevolution2) | File replacement | Low | 🟡 Medium |
| 31 | S.T.A.L.K.E.R. 2: Heart of Chornobyl | 2,348 | [stalker2heartofchornobyl](https://www.nexusmods.com/stalker2heartofchornobyl) | File replacement | Low | 🟡 Medium |
| 32 | Subnautica | 2,322 | [subnautica](https://www.nexusmods.com/subnautica) | BepInEx / QMods | Medium | 🟡 Medium |
| 33 | Resident Evil 2 (2019) | 2,208 | [residentevil22019](https://www.nexusmods.com/residentevil22019) | REFramework | Medium | 🟡 Medium |
| 34 | Marvel's Spider-Man 2 | 2,202 | [marvelsspiderman2](https://www.nexusmods.com/marvelsspiderman2) | File replacement | Low | 🟡 Medium |
| 35 | Final Fantasy VII Rebirth | 2,201 | [finalfantasy7rebirth](https://www.nexusmods.com/finalfantasy7rebirth) | File replacement | Low | 🟡 Medium |
| 36 | Avatar: Frontiers of Pandora | 2,158 | [avatarfrontiersofpandora](https://www.nexusmods.com/avatarfrontiersofpandora) | File replacement | Low | 🟡 Medium |
| 37 | Dragon's Dogma 2 | 2,150 | [dragonsdogma2](https://www.nexusmods.com/dragonsdogma2) | File replacement | Low | 🟡 Medium |
| 38 | My Winter Car | 2,146 | [mywintercar](https://www.nexusmods.com/mywintercar) | MSCLoader | Medium | 🟡 Medium |
| 39 | Kingdom Hearts III | 2,132 | [kingdomhearts3](https://www.nexusmods.com/kingdomhearts3) | File replacement | Low | 🟡 Medium |
| 40 | Planet Zoo | 2,068 | [planetzoo](https://www.nexusmods.com/planetzoo) | File replacement | Low | 🟡 Medium |

---

## Priority Recommendations

### Highest Impact (3,000+ mods, not yet supported)

- **Helldivers 2** (14,045 mods)
- **Marvel Rivals** (10,716 mods)
- **Mount & Blade II: Bannerlord** (10,443 mods) — requires Module system
- **Star Wars: Battlefront II (2017)** (9,979 mods) — requires Frosty Mod Manager
- **Elden Ring** (8,168 mods) — requires ModEngine2, EAC considerations
- **Red Dead Redemption 2** (6,902 mods) — requires Script Hook
- **Resident Evil 4 (2023)** (6,112 mods) — requires REFramework / Fluffy Manager
- **My Summer Car** (5,621 mods) — requires MSCLoader
- **Ready or Not** (5,603 mods)
- **Marvel's Spider-Man Remastered** (4,536 mods)
- **Oblivion Remastered** (4,432 mods)
- **Monster Hunter Wilds** (4,217 mods)
- **Palworld** (4,012 mods) — requires UE4SS / BepInEx
- **Devil May Cry 5** (3,752 mods) — requires REFramework
- **Valheim** (3,636 mods) — requires BepInEx
- **Blade & Sorcery: Nomad** (3,493 mods)
- **Fallout 76** (3,442 mods)
- **Street Fighter 6** (3,436 mods) — requires REFramework
- **Monster Hunter Rise** (3,431 mods) — requires REFramework
- **Dragon Age: Inquisition** (3,396 mods) — requires Frosty Mod Manager
- **Stellar Blade** (3,336 mods)
- **Ace Combat 7: Skies Unknown** (3,252 mods)
- **Kingdom Come: Deliverance II** (3,111 mods)

### Quick Wins (1,000+ mods, simple file replacement, no framework needed)

- **Helldivers 2** (14,045 mods)
- **Marvel Rivals** (10,716 mods)
- **Ready or Not** (5,603 mods)
- **Marvel's Spider-Man Remastered** (4,536 mods)
- **Oblivion Remastered** (4,432 mods)
- **Monster Hunter Wilds** (4,217 mods)
- **Blade & Sorcery: Nomad** (3,493 mods)
- **Fallout 76** (3,442 mods)
- **Stellar Blade** (3,336 mods)
- **Ace Combat 7: Skies Unknown** (3,252 mods)
- **Kingdom Come: Deliverance II** (3,111 mods)
- **Mass Effect Legendary Edition** (2,735 mods)
- **Guitar Hero World Tour** (2,622 mods)
- **Resident Evil Requiem** (2,593 mods)
- **Batman: Arkham Knight** (2,578 mods)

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