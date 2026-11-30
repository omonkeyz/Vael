use super::game::Feature;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum PageId {
    Main,
    Player,
    Models,
    Vehicle,
    Spawn,
    World,
    Weapons,
    Settings,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Setting {
    Side,
    Size,
    Colour,
    FpsLine,
    StatsPanel,
    Close,
    Snapshot,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Target {
    Game(Feature),
    Layer(Setting),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Sub(PageId),
    Toggle(Target),
    Choice(Target, &'static [&'static str]),
    Action(Target),
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Item {
    pub(crate) label: &'static str,
    pub(crate) caption: &'static str,
    pub(crate) kind: Kind,
}

pub(crate) struct Page {
    pub(crate) id: PageId,
    pub(crate) title: &'static str,
    pub(crate) items: &'static [Item],
}

const fn sub(label: &'static str, caption: &'static str, page: PageId) -> Item {
    Item { label, caption, kind: Kind::Sub(page) }
}
const fn game_toggle(label: &'static str, caption: &'static str, f: Feature) -> Item {
    Item { label, caption, kind: Kind::Toggle(Target::Game(f)) }
}
const fn game_action(label: &'static str, caption: &'static str, f: Feature) -> Item {
    Item { label, caption, kind: Kind::Action(Target::Game(f)) }
}
const fn game_choice(label: &'static str, caption: &'static str, f: Feature, values: &'static [&'static str]) -> Item {
    Item { label, caption, kind: Kind::Choice(Target::Game(f), values) }
}

pub(crate) const RUN_SPEEDS: &[&str] = &["Normal", "Medium", "Fast", "Fastest"];
pub(crate) const HOURS: &[&str] = &[
    "00:00", "01:00", "02:00", "03:00", "04:00", "05:00", "06:00", "07:00", "08:00", "09:00", "10:00", "11:00",
    "12:00", "13:00", "14:00", "15:00", "16:00", "17:00", "18:00", "19:00", "20:00", "21:00", "22:00", "23:00",
];
pub(crate) const WEATHERS: &[&str] = &["Clear", "Sunny", "Clouds", "Overcast", "Rain", "Thunder", "Fog", "Smog"];
pub(crate) const WATER_LEVELS: &[&str] = &["Normal", "Low", "High", "Flood"];
pub(crate) const SIDES: &[&str] = &["Left", "Right"];
pub(crate) const SIZES: &[&str] = &["Small", "Normal", "Large"];
pub(crate) const COLOURS: &[&str] = &["Blue", "Red", "Green", "Purple", "Orange"];

#[cfg(test)]
pub(crate) const CHARACTERS: &[&str] = &["Mandy", "Jason", "Lucia"];
#[cfg(test)]
pub(crate) const VEHICLES: &[&str] = &["Sports Car", "Muscle Car", "Motorbike", "Helicopter", "Boat"];

const MAIN: &[Item] = &[
    sub("Player", "Your character: model, health, wanted level, movement", PageId::Player),
    sub("Vehicle", "Spawn and fix vehicles", PageId::Vehicle),
    sub("World", "Time of day, weather, water level, teleport", PageId::World),
    sub("Weapons", "Weapons and ammunition", PageId::Weapons),
    sub("Settings", "How this menu looks", PageId::Settings),
];

const PLAYER: &[Item] = &[
    sub("Change Model", "Play as another story character", PageId::Models),
    game_toggle("Invincible", "Take no damage", Feature::Invincible),
    game_toggle("Never Wanted", "The police never come after you", Feature::NeverWanted),
    game_action("Clear Wanted Level", "Lose the stars you have now", Feature::ClearWanted),
    game_action("Heal", "Fill health and armour", Feature::Heal),
    game_toggle("Super Jump", "Jump much higher", Feature::SuperJump),
    game_choice("Run Speed", "How fast you run and swim", Feature::RunSpeed, RUN_SPEEDS),
];

const MODELS: &[Item] = &[
    game_action("Mandy", "Change your character model to Mandy", Feature::Model(0)),
    game_action("Jason", "Change your character model to Jason", Feature::Model(1)),
    game_action("Lucia", "Change your character model to Lucia", Feature::Model(2)),
];

const VEHICLE: &[Item] = &[
    sub("Spawn Vehicle", "Put a vehicle in front of you", PageId::Spawn),
    game_action("Repair Vehicle", "Fix the vehicle you are in", Feature::RepairVehicle),
    game_toggle("Indestructible Vehicle", "The vehicle you are in takes no damage", Feature::VehicleGod),
];

const SPAWN: &[Item] = &[
    game_action("Sports Car", "Spawn a sports car", Feature::Spawn(0)),
    game_action("Muscle Car", "Spawn a muscle car", Feature::Spawn(1)),
    game_action("Motorbike", "Spawn a motorbike", Feature::Spawn(2)),
    game_action("Helicopter", "Spawn a helicopter", Feature::Spawn(3)),
    game_action("Boat", "Spawn a boat", Feature::Spawn(4)),
];

const WORLD: &[Item] = &[
    game_action("Teleport to Waypoint", "Go to the marker set on the map", Feature::TeleportWaypoint),
    game_choice("Time of Day", "Set the clock", Feature::TimeOfDay, HOURS),
    game_choice("Weather", "Set the weather", Feature::Weather, WEATHERS),
    game_toggle("Freeze Time", "Stop the clock", Feature::FreezeTime),
    game_choice("Water Level", "Raise or lower the sea", Feature::WaterLevel, WATER_LEVELS),
];

const WEAPONS: &[Item] = &[
    game_action("Give All Weapons", "Every weapon, with ammunition", Feature::GiveAllWeapons),
    game_toggle("Infinite Ammo", "Never run out or reload", Feature::InfiniteAmmo),
];

const SETTINGS: &[Item] = &[
    Item { label: "Menu Side", caption: "Which side of the screen the menu sits on", kind: Kind::Choice(Target::Layer(Setting::Side), SIDES) },
    Item { label: "Menu Size", caption: "How big the menu is drawn", kind: Kind::Choice(Target::Layer(Setting::Size), SIZES) },
    Item { label: "Header Colour", caption: "Colour of the title bar", kind: Kind::Choice(Target::Layer(Setting::Colour), COLOURS) },
    Item { label: "FPS Line", caption: "Frame rate at the top left while the menu is closed", kind: Kind::Toggle(Target::Layer(Setting::FpsLine)) },
    Item { label: "Stats Panel", caption: "The layer's numbers panel (also F3)", kind: Kind::Toggle(Target::Layer(Setting::StatsPanel)) },
    Item { label: "Close Menu", caption: "Hold RB and press D-pad Left to open it again", kind: Kind::Action(Target::Layer(Setting::Close)) },
    Item { label: "Memory Snapshot", caption: "Write the game's memory to the dump folder (also F8)", kind: Kind::Action(Target::Layer(Setting::Snapshot)) },
];

pub(crate) const PAGES: &[Page] = &[
    Page { id: PageId::Main, title: "Main Menu", items: MAIN },
    Page { id: PageId::Player, title: "Player", items: PLAYER },
    Page { id: PageId::Models, title: "Change Model", items: MODELS },
    Page { id: PageId::Vehicle, title: "Vehicle", items: VEHICLE },
    Page { id: PageId::Spawn, title: "Spawn Vehicle", items: SPAWN },
    Page { id: PageId::World, title: "World", items: WORLD },
    Page { id: PageId::Weapons, title: "Weapons", items: WEAPONS },
    Page { id: PageId::Settings, title: "Settings", items: SETTINGS },
];

pub(crate) fn layer_works(setting: Setting) -> bool {
    match setting {
        Setting::Snapshot => super::snapshots_enabled(),
        _ => true,
    }
}

pub(crate) fn page(id: PageId) -> &'static Page {
    PAGES.iter().find(|p| p.id == id).unwrap_or(&PAGES[0])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_page_is_listed_once_and_reachable() {
        for p in PAGES {
            assert_eq!(PAGES.iter().filter(|q| q.id == p.id).count(), 1);
            assert!(!p.items.is_empty(), "{}", p.title);
        }
        let mut seen = vec![PageId::Main];
        let mut i = 0;
        while i < seen.len() {
            for item in page(seen[i]).items {
                if let Kind::Sub(next) = item.kind
                    && !seen.contains(&next)
                {
                    seen.push(next);
                }
            }
            i += 1;
        }
        assert_eq!(seen.len(), PAGES.len());
    }

    #[test]
    fn lists_match_their_pages() {
        assert_eq!(page(PageId::Models).items.len(), CHARACTERS.len());
        assert_eq!(page(PageId::Spawn).items.len(), VEHICLES.len());
        for (i, item) in page(PageId::Models).items.iter().enumerate() {
            assert_eq!(item.label, CHARACTERS[i]);
        }
        assert_eq!(WATER_LEVELS.len(), super::super::game::WATER_OFFSETS.len());
        assert_eq!(super::super::game::WATER_OFFSETS[0], 0.0);
    }
}
