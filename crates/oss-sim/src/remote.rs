//! Ships driven by the network: other players, as the server reports them.
//!
//! Each client simulates only its own ship authoritatively. Other ships are placed
//! from position packets and then extrapolated by the normal physics between updates
//! (they bounce off walls but never respawn, warp or take damage locally); the weapons
//! they fire are recreated from weapon packets so every client sees the same shots.

use crate::fixed::{DIRECTION_HEADINGS, POS_SCALE, Pos, VEL_SCALE, Vec2, Vel, heading, scale_unit};
use crate::ship::{Ship, ShipState, toggle};
use crate::weapons::{ProjectileKind, shrap_seed, vel};
use crate::world::{Event, World, move_axis};

/// Longest a reported position is carried forward (1 s).
const MAX_EXTRAPOLATION: u32 = 100;
/// Ticks over which a small correction is blended in (Continuum uses 200 ms).
const LERP_TICKS: u32 = 20;
/// Corrections of four tiles or more on either axis jump instead of gliding.
const SNAP_DISTANCE: i64 = 64 * POS_SCALE;
/// A remote ship not heard from for this long (2 s) is hidden until its next report:
/// not moved, drawn or hit, as by the original client (nullspace `kPlayerTimeout`
/// and `IsSynchronized`, MIT). Zones send a parked or distant ship far less often
/// than a moving one, every 0.4 s or 1.25 s, so it must not be shorter.
pub const SILENT_TICKS: u32 = 200;
/// The ship explosion's length (0.8 s). A killed ship stays dead for the arena's
/// enter delay and this, as in the original client (nullspace `OnPlayerDeath` for
/// other players, `ShipController` for your own, MIT).
pub const EXPLOSION_TICKS: u32 = 80;

/// How long a killed ship stays dead, yours or another player's: the arena's
/// enter delay and the explosion.
///
/// With an enter delay of 0 it is 0, as before the explosion was added: you
/// respawn at once, and another player shows again at their next report. The
/// step from 0 to 81 ticks at an enter delay of 1 is meant: only 0 is kept as
/// it was. What
/// the original client does there is not confirmed. The candidates: respawn at
/// once (this); respawn after the explosion; or, as nullspace does (MIT), never
/// respawn on its own, the ship live again where it died once the explosion is
/// over.
pub fn death_hide(enter_delay: u32) -> u32 {
    if enter_delay == 0 {
        0
    } else {
        enter_delay.wrapping_add(EXPLOSION_TICKS)
    }
}

/// What a weapon packet says was fired.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteWeaponKind {
    Bullet,
    BouncingBullet,
    Bomb,
    ProximityBomb,
    Repel,
    Decoy,
    Burst,
    Thor,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemoteWeapon {
    pub kind: RemoteWeaponKind,
    /// 0..=3.
    pub level: u8,
    /// Multifire for bullets, mine for bombs.
    pub alternate: bool,
    pub shrap: u8,
    pub shrap_level: u8,
    pub shrap_bouncing: bool,
}

/// A position report for a remote ship, in wire units.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RemoteState {
    /// Pixels.
    pub x: i32,
    pub y: i32,
    /// Pixels per 10 s.
    pub x_speed: i32,
    pub y_speed: i32,
    /// 0..40.
    pub direction: u8,
    pub toggles: u8,
    pub bounty: u32,
    pub energy: Option<u32>,
}

impl World {
    pub fn ship_index(&self, id: u16) -> Option<usize> {
        self.ships.iter().position(|s| s.id == id)
    }

    /// Adds a network-driven ship. It stays dead (invisible) until its first position.
    pub fn add_remote_ship(&mut self, id: u16, kind: u8, freq: u16) -> usize {
        if let Some(i) = self.ship_index(id) {
            self.ships.remove(i);
        }
        let kind = kind.min(7);
        let mut ship = Ship::new(id, kind, freq, &self.settings.ships[kind as usize]);
        ship.takes_damage = false;
        ship.remote = true;
        ship.state = ShipState::Dead {
            respawn_tick: self.tick,
        };
        self.ships.push(ship);
        self.ships.len() - 1
    }

    pub fn remove_ship(&mut self, id: u16) {
        self.ships.retain(|s| s.id != id);
    }

    /// Places a remote ship from a position report; `age_ticks` is how old the report
    /// is, and the ship is moved forward along its velocity by that much. As
    /// [`World::place_remote`] with no upload time in the age.
    pub fn set_remote_state(&mut self, index: usize, st: &RemoteState, age_ticks: u32) {
        self.place_remote(index, st, age_ticks, 0);
    }

    /// Places a remote ship from a position report. `age_ticks` is how old the
    /// report is (the ship is moved forward along its velocity by that much), and
    /// `latency_ticks` the part of it that is the report's upload time, the latency
    /// byte the server adds: silence is counted from the report's stamp without it,
    /// as the original client counts it.
    ///
    /// The report is kept but the ship is not shown when:
    /// - it was killed and its respawn time has not come (the arena's enter delay
    ///   and the explosion): a report sent before the kill and passed on after it
    ///   would otherwise put the ship back, alive, where it died. A report with the
    ///   flash bit sent after the kill is the player back (a respawn flashes), and
    ///   ends the hide early;
    /// - the report is already [`SILENT_TICKS`] old by its stamp.
    ///
    /// Kept, a shot fired with the report leaves from where the report says and not
    /// from where the ship was last shown. The first report after that shows the
    /// ship, as for a ship not yet seen.
    pub fn place_remote(
        &mut self,
        index: usize,
        st: &RemoteState,
        age_ticks: u32,
        latency_ticks: u32,
    ) {
        let Some(ship) = self.ships.get(index) else {
            return;
        };
        // Where the ship is now: the reported state carried forward `age` ticks,
        // bouncing off walls on the way.
        let radius = self.settings.ships[ship.kind as usize % 8].radius_pixels();
        let bounce = self.settings.bounce_factor.max(1) as i64;
        let mut probe = ship.clone();
        probe.pos = Pos::new(st.x as i64 * POS_SCALE, st.y as i64 * POS_SCALE);
        probe.vel = Vel::from_wire(st.x_speed, st.y_speed);
        probe.lerp_ticks = 0;
        let terrain = self.terrain();
        for _ in 0..age_ticks.min(MAX_EXTRAPOLATION) {
            move_axis(&terrain, &mut probe, radius, 0, bounce);
            move_axis(&terrain, &mut probe, radius, 1, bounce);
        }
        let (pos, v) = (probe.pos, probe.vel);

        let tick = self.tick;
        let since_stamp = age_ticks.saturating_sub(latency_ticks);
        let longest_hide = death_hide(self.settings.enter_delay);
        let ship = &mut self.ships[index];
        ship.heard_tick = tick.wrapping_sub(since_stamp);
        ship.rotation = (st.direction as u32 % 40) * 1000;
        // A respawn time further ahead than any hide is from a clock that has since
        // moved back: taken as passed, or the ship could stay hidden for as long.
        // A report with the flash bit sent after the kill is the player back in
        // the game (a respawn flashes), and ends the hide however much of it is
        // left: the hide is only a guess at when they return, and real players
        // were seen back 0.14-0.3 s after it ran out, every one of them flashing.
        // One sent before the kill (a warp just before dying) doesn't.
        let sent = tick.wrapping_sub(since_stamp);
        let flashing = st.toggles & toggle::FLASH != 0;
        let killed = matches!(ship.state, ShipState::Dead { respawn_tick } if {
            let left = respawn_tick.wrapping_sub(tick) as i32;
            let killed_at = respawn_tick.wrapping_sub(longest_hide);
            let back = flashing && sent.wrapping_sub(killed_at) as i32 > 0;
            left > 0 && left as u32 <= longest_hide && !back
        });
        if killed || since_stamp >= SILENT_TICKS {
            if !killed {
                ship.state = ShipState::Dead { respawn_tick: tick };
            }
            ship.pos = pos;
            ship.prev_pos = pos;
            ship.vel = v;
            ship.lerp_ticks = 0;
            return;
        }
        let was_alive = ship.is_alive();
        ship.state = ShipState::Alive;
        ship.vel = v;
        let (dx, dy) = (pos.x - ship.pos.x, pos.y - ship.pos.y);
        let far = dx.abs() >= SNAP_DISTANCE || dy.abs() >= SNAP_DISTANCE;
        if !was_alive || far || st.toggles & toggle::FLASH != 0 {
            // Just spawned, warped or badly out of step: jump there.
            ship.pos = pos;
            ship.prev_pos = pos;
            ship.lerp_ticks = 0;
        } else {
            // Close: glide the difference in over the next 200 ms.
            ship.lerp = Vel {
                x: (dx / LERP_TICKS as i64) as i32,
                y: (dy / LERP_TICKS as i64) as i32,
            };
            ship.lerp_ticks = LERP_TICKS;
        }
        ship.toggles = st.toggles;
        ship.bounty = st.bounty;
        if let Some(e) = st.energy {
            ship.energy = e.min(i32::MAX as u32 / 1000) as i32 * 1000;
        }
    }

    /// Marks a ship dead after a kill reported by the server, for the arena's
    /// enter delay and the explosion, as the original client does (nullspace
    /// `OnPlayerDeath`, MIT). A remote ship already hidden (silent, or not yet
    /// seen) gets the same hide, so a report sent before the kill can't show it;
    /// only a ship that was shown explodes.
    pub fn kill_ship(&mut self, id: u16, killer: u16, events: &mut Vec<Event>) {
        let hidden = death_hide(self.settings.enter_delay);
        let tick = self.tick;
        let Some(ship) = self
            .ships
            .iter_mut()
            .find(|s| s.id == id && (s.remote || s.is_alive()))
        else {
            return;
        };
        let was_alive = ship.is_alive();
        ship.state = ShipState::Dead {
            respawn_tick: tick.wrapping_add(hidden),
        };
        ship.vel = Vel::default();
        if was_alive {
            events.push(Event::ShipKilled {
                ship: id,
                killer,
                pos: ship.pos,
            });
        }
    }

    /// Fires the weapon of a report that was not taken (older than the last, or
    /// badly stamped) as a taken report's would be fired, and then leaves the ship
    /// as it was: the original client fires every weapon it is sent, whatever the
    /// order (nullspace `WeaponManager::OnWeaponPacket`, MIT). Like a taken
    /// report's, the shot leaves with the report's heading and velocity, from the
    /// report's place if that is a jump away (a hidden ship, or 64 px or more), and
    /// from where the ship is drawn if it is close. `age_ticks` and
    /// `latency_ticks` are as for [`World::place_remote`].
    pub fn fire_remote_from(
        &mut self,
        index: usize,
        st: &RemoteState,
        age_ticks: u32,
        latency_ticks: u32,
        w: RemoteWeapon,
        events: &mut Vec<Event>,
    ) {
        let Some(ship) = self.ships.get(index).cloned() else {
            return;
        };
        self.place_remote(index, st, age_ticks, latency_ticks);
        self.fire_remote(index, w, events);
        self.ships[index] = ship;
    }

    /// Recreates a weapon fired by ship `index` (already placed with
    /// [`World::set_remote_state`] at the moment of firing).
    pub fn fire_remote(&mut self, index: usize, w: RemoteWeapon, events: &mut Vec<Event>) {
        let Some(ship) = self.ships.get(index) else {
            return;
        };
        let s = self.settings.ships[ship.kind as usize];
        let tick = self.tick;
        let (id, freq) = (ship.id, ship.freq);
        let p = ship.pos.pixels();
        let origin = Pos::from_pixels(p.x, p.y);
        let base = {
            let v = ship.vel.to_wire();
            Vel::from_wire(v.x, v.y)
        };
        let direction = ship.direction();
        let fwd = DIRECTION_HEADINGS[direction as usize];
        let rotation = ship.rotation;
        let level = w.level.min(3);
        let add = |a: Vel, b: Vec2<i64>| Vel::new(a.x + b.x as i32, a.y + b.y as i32);

        match w.kind {
            RemoteWeaponKind::Bullet | RemoteWeaponKind::BouncingBullet => {
                let end = tick.wrapping_add(self.settings.bullet_alive_time);
                let bouncing = w.kind == RemoteWeaponKind::BouncingBullet;
                let spawn = |world: &mut World, pos: Pos, unit: Vec2<i32>| {
                    let v = add(
                        base,
                        scale_unit(unit, s.bullet_speed as i64 * VEL_SCALE as i64),
                    );
                    let mut pr =
                        world.new_projectile(id, freq, ProjectileKind::Bullet, level, pos, v, end);
                    pr.bouncing = bouncing;
                    world.projectiles.push(pr);
                };
                if s.double_barrel {
                    let off = scale_unit(
                        Vec2::new(-fwd.y, fwd.x),
                        s.radius_pixels() as i64 * 3 / 4 * POS_SCALE,
                    );
                    spawn(self, Pos::new(origin.x - off.x, origin.y - off.y), fwd);
                    spawn(self, Pos::new(origin.x + off.x, origin.y + off.y), fwd);
                } else {
                    spawn(self, origin, fwd);
                }
                if w.alternate {
                    let spread = s.multi_fire_angle as i64 * 40_000 / (111 * 360);
                    let b = direction as i64 * 1000;
                    spawn(self, origin, heading(b + spread));
                    spawn(self, origin, heading(b - spread));
                }
                events.push(Event::FiredGun {
                    ship: id,
                    level,
                    multifire: w.alternate,
                });
            }
            RemoteWeaponKind::Bomb | RemoteWeaponKind::ProximityBomb | RemoteWeaponKind::Thor => {
                let thor = w.kind == RemoteWeaponKind::Thor;
                let mine = w.alternate && !thor;
                let (kind, v, life) = if thor {
                    let v = add(
                        base,
                        scale_unit(fwd, s.bomb_speed as i64 * VEL_SCALE as i64),
                    );
                    (ProjectileKind::Thor, v, self.settings.bomb_alive_time)
                } else if mine {
                    (
                        ProjectileKind::Mine,
                        Vel::default(),
                        self.settings.mine_alive_time,
                    )
                } else {
                    let v = add(
                        base,
                        scale_unit(fwd, s.bomb_speed as i64 * VEL_SCALE as i64),
                    );
                    (ProjectileKind::Bomb, v, self.settings.bomb_alive_time)
                };
                let mut pr = self.new_projectile(
                    id,
                    freq,
                    kind,
                    if thor { 0 } else { level },
                    origin,
                    v,
                    tick.wrapping_add(life),
                );
                pr.bounces_left = if kind == ProjectileKind::Bomb {
                    s.bomb_bounce_count
                } else {
                    0
                };
                pr.emp = s.emp_bomb && !thor;
                pr.proximity = thor || w.kind == RemoteWeaponKind::ProximityBomb;
                pr.shrap = w.shrap;
                pr.shrap_level = w.shrap_level.min(3);
                pr.shrap_bouncing = w.shrap_bouncing;
                pr.rng_seed = shrap_seed(&pr);
                self.projectiles.push(pr);
                events.push(match (thor, mine) {
                    (true, _) => Event::ThorFired { ship: id },
                    (_, true) => Event::LaidMine { ship: id, level },
                    _ => Event::FiredBomb { ship: id, level },
                });
            }
            RemoteWeaponKind::Burst => {
                let count = s.burst_shrapnel.max(1) as i64;
                let end = tick.wrapping_add(self.settings.bullet_alive_time);
                for i in 0..count {
                    let v = vel(scale_unit(
                        heading(i * 40_000 / count),
                        s.burst_speed as i64 * VEL_SCALE as i64,
                    ));
                    let mut pr =
                        self.new_projectile(id, freq, ProjectileKind::Burst, 0, origin, v, end);
                    pr.bouncing = true;
                    self.projectiles.push(pr);
                }
                events.push(Event::BurstFired { ship: id });
            }
            RemoteWeaponKind::Decoy => {
                let end = tick.wrapping_add(self.settings.decoy_alive_time);
                let mut pr =
                    self.new_projectile(id, freq, ProjectileKind::Decoy, 0, origin, base, end);
                pr.launch_rotation = rotation;
                pr.bouncing = true;
                self.projectiles.push(pr);
                events.push(Event::DecoyLaunched { ship: id });
            }
            RemoteWeaponKind::Repel => {
                self.repel(index, events);
                events.push(Event::Repelled {
                    ship: id,
                    pos: origin,
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ArenaSettings, ShipInput, TileMap};

    fn world() -> World {
        let mut s = ArenaSettings::default();
        for ship in &mut s.ships {
            ship.initial_bounty = 0;
        }
        s.exact_damage = true;
        let mut w = World::new(TileMap::empty(), s, 1);
        w.prize_seed = 0;
        w
    }

    #[test]
    fn remote_ship_follows_reports_and_extrapolates() {
        let mut w = world();
        let i = w.add_remote_ship(7, 2, 1);
        assert!(!w.ships[i].is_alive());
        let st = RemoteState {
            x: 8000,
            y: 8000,
            x_speed: 1000,
            direction: 10,
            ..Default::default()
        };
        w.set_remote_state(i, &st, 10);
        // 10 ticks old at 1000 px/10s = 10 px further on.
        assert_eq!(w.ships[i].pos.pixels(), Vec2::new(8010, 8000));
        w.step(&[]);
        assert_eq!(w.ships[i].pos.pixels(), Vec2::new(8011, 8000));
        // Dead remote ships stay dead until the next report.
        let mut ev = Vec::new();
        w.kill_ship(7, 3, &mut ev);
        for _ in 0..500 {
            w.step(&[]);
        }
        assert!(!w.ships[w.ship_index(7).unwrap()].is_alive());
    }

    /// A remote ship is carried along its reported velocity and nothing else, as
    /// the original clients do. It used to run the local ship's physics, whose
    /// top-speed cap (the ship's *initial* speed, since a remote ship never gets
    /// prizes) braked anyone flying faster -- afterburner, speed prizes -- between
    /// every report, and the next report pulled it forward again.
    #[test]
    fn a_remote_ship_keeps_its_reported_speed() {
        let mut w = world();
        let i = w.add_remote_ship(7, 0, 1);
        let initial = w.settings.ships[0].initial_speed as i32;
        let fast = initial + 1500;
        let st = RemoteState {
            x: 4000,
            y: 8000,
            x_speed: fast,
            direction: 10,
            toggles: toggle::STEALTH | toggle::CLOAK,
            energy: Some(5),
            ..Default::default()
        };
        w.set_remote_state(i, &st, 0);
        let start = w.ships[i].pos;
        for _ in 0..100 {
            w.step(&[]);
        }
        let s = &w.ships[i];
        // 100 ticks = 1 s = a tenth of the per-10-s speed.
        assert_eq!(s.pos.x - start.x, fast as i64 * POS_SCALE / 10);
        assert_eq!(s.pos.y, start.y);
        assert_eq!(s.vel, Vel::from_wire(fast, 0));
        // Toggles and energy are what the report said, not this world's upkeep.
        assert_eq!(s.toggles, toggle::STEALTH | toggle::CLOAK);
        assert_eq!(s.energy, 5_000);
        assert_eq!(s.rotation, 10_000);
    }

    /// A correction glide that meets a wall bounces with the ship, the way its
    /// velocity does (nullspace reflects its lerp velocity too), rather than being
    /// dropped and leaving the ship short of where the report put it.
    #[test]
    fn a_remote_ships_glide_bounces_with_it() {
        let mut map = TileMap::empty();
        for y in 0..1024 {
            map.set(520, y, 1);
        }
        let mut w = World::new(map, ArenaSettings::default(), 1);
        let i = w.add_remote_ship(7, 0, 1);
        let at = |x| RemoteState {
            x,
            y: 8000,
            x_speed: 0,
            ..Default::default()
        };
        w.set_remote_state(i, &at(8260), 0);
        // A small correction toward the wall at x = 8320.
        w.set_remote_state(i, &at(8312), 0);
        assert!(w.ships[i].lerp_ticks > 0 && w.ships[i].lerp.x > 0);
        let mut bounced = false;
        for _ in 0..20 {
            bounced |= w
                .step(&[])
                .iter()
                .any(|e| matches!(e, Event::WallBounce { .. }));
        }
        assert!(bounced, "the glide reaches the wall");
        assert!(w.ships[i].lerp.x < 0, "and is reflected by it");
        assert!(w.ships[i].pos.pixels().x < 8320);
    }

    #[test]
    fn remote_bullets_hit_the_local_ship() {
        let mut w = world();
        let me = w.add_ship(1, 0, 0);
        w.ships[me].pos = Pos::from_pixels(8000, 8000);
        w.ships[me].energy = 100_000;
        let r = w.add_remote_ship(2, 0, 1);
        w.set_remote_state(
            r,
            &RemoteState {
                x: 7900,
                y: 8000,
                direction: 10,
                ..Default::default()
            },
            0,
        );
        let mut ev = Vec::new();
        let gun = RemoteWeapon {
            kind: RemoteWeaponKind::Bullet,
            level: 0,
            alternate: false,
            shrap: 0,
            shrap_level: 0,
            shrap_bouncing: false,
        };
        w.fire_remote(r, gun, &mut ev);
        assert_eq!(w.projectiles.len(), 1);
        let mut hit = false;
        for _ in 0..100 {
            hit |= w.step(&[ShipInput::default()]).iter().any(|e| {
                matches!(
                    e,
                    Event::ShipKilled {
                        ship: 1,
                        killer: 2,
                        ..
                    }
                )
            });
        }
        assert!(hit, "200 damage kills a ship with 100 energy");
    }

    /// A report sent before a kill can arrive after it. It must not put the ship
    /// back, alive, where it died: a killed ship stays hidden for the enter delay
    /// and the explosion, and the first report after that shows it.
    #[test]
    fn a_late_report_cannot_revive_a_killed_ship() {
        let mut w = world();
        w.settings.enter_delay = 200;
        let i = w.add_remote_ship(7, 2, 1);
        let at = |x| RemoteState {
            x,
            y: 8000,
            ..Default::default()
        };
        w.set_remote_state(i, &at(8000), 0);
        let killed_at = w.tick;
        w.kill_ship(7, 3, &mut Vec::new());
        // Reports keep coming during the hide; none shows the ship.
        while w.tick.wrapping_sub(killed_at) < 200 + EXPLOSION_TICKS - 1 {
            w.step(&[]);
            w.set_remote_state(i, &at(8100), 5);
            assert!(!w.ships[i].is_alive(), "hidden at +{}", w.tick - killed_at);
        }
        w.step(&[]);
        assert_eq!(w.tick - killed_at, 280);
        w.set_remote_state(i, &at(9000), 0);
        assert!(w.ships[i].is_alive());
        assert_eq!(
            w.ships[i].pos.pixels(),
            Vec2::new(9000, 8000),
            "shown where reported"
        );
    }

    /// A ship not heard from for 2 s is hidden rather than flown on, and shown
    /// again, where it is reported, by the next report.
    #[test]
    fn a_silent_ship_is_hidden_after_two_seconds() {
        let mut w = world();
        let i = w.add_remote_ship(7, 2, 1);
        let st = RemoteState {
            x: 8000,
            y: 8000,
            x_speed: 1000,
            ..Default::default()
        };
        w.set_remote_state(i, &st, 0);
        for _ in 0..SILENT_TICKS - 1 {
            w.step(&[]);
        }
        assert!(w.ships[i].is_alive(), "199 ticks: still shown");
        assert_eq!(w.ships[i].pos.pixels(), Vec2::new(8199, 8000));
        w.step(&[]);
        assert!(!w.ships[i].is_alive(), "200 ticks: hidden");
        w.step(&[]);
        assert_eq!(
            w.ships[i].pos.pixels(),
            Vec2::new(8199, 8000),
            "and not moved on"
        );
        // 21 px on: under the snap distance, so a shown ship would glide there.
        w.set_remote_state(i, &RemoteState { x: 8220, ..st }, 0);
        assert!(w.ships[i].is_alive());
        assert_eq!(
            w.ships[i].pos.pixels(),
            Vec2::new(8220, 8000),
            "shown at once where reported, not glided"
        );
    }

    /// Silence counts from when the last report was sent: one that was already
    /// old on arrival leaves less time.
    #[test]
    fn silence_counts_from_when_the_report_was_sent() {
        let mut w = world();
        let i = w.add_remote_ship(7, 2, 1);
        w.set_remote_state(
            i,
            &RemoteState {
                x: 8000,
                y: 8000,
                ..Default::default()
            },
            50,
        );
        for _ in 0..SILENT_TICKS - 51 {
            w.step(&[]);
        }
        assert!(w.ships[i].is_alive());
        w.step(&[]);
        assert!(!w.ships[i].is_alive());
    }

    fn gun() -> RemoteWeapon {
        RemoteWeapon {
            kind: RemoteWeaponKind::Bullet,
            level: 0,
            alternate: false,
            shrap: 0,
            shrap_level: 0,
            shrap_bouncing: false,
        }
    }

    fn at(x: i32) -> RemoteState {
        RemoteState {
            x,
            y: 8000,
            direction: 10,
            ..Default::default()
        }
    }

    /// Silence counts from the report's stamp, not from its age with the upload
    /// time in it: a report 250 ticks old of which 60 were its upload is 190 ticks
    /// into its silence, and shown.
    #[test]
    fn silence_leaves_out_the_upload_time() {
        let mut w = world();
        let i = w.add_remote_ship(7, 2, 1);
        w.place_remote(i, &at(8000), 250, 60);
        assert!(w.ships[i].is_alive());
        for _ in 0..9 {
            w.step(&[]);
        }
        assert!(w.ships[i].is_alive(), "199 ticks by its stamp");
        w.step(&[]);
        assert!(!w.ships[i].is_alive(), "200");
    }

    /// A report already 2 s old by its stamp is never shown, not even for a frame.
    #[test]
    fn a_report_too_old_to_show_is_kept_hidden() {
        let mut w = world();
        let i = w.add_remote_ship(7, 2, 1);
        w.set_remote_state(i, &at(8000), 0);
        assert!(w.ships[i].is_alive());
        w.place_remote(i, &at(8100), 230, 20);
        assert!(!w.ships[i].is_alive(), "210 ticks old by its stamp");
        w.set_remote_state(i, &at(8110), 0);
        assert!(w.ships[i].is_alive(), "and the next good one shows it");
    }

    /// With no enter delay, as before the explosion was added: another player
    /// killed shows again at their next report, and your own ship respawns at
    /// once. What the original does here is unconfirmed (see [`death_hide`]).
    #[test]
    fn with_no_enter_delay_nothing_waits_for_the_explosion() {
        let mut w = world();
        w.settings.enter_delay = 0;
        let i = w.add_remote_ship(7, 2, 1);
        w.set_remote_state(i, &at(8000), 0);
        w.kill_ship(7, 3, &mut Vec::new());
        w.step(&[]);
        w.set_remote_state(i, &at(8100), 0);
        assert!(w.ships[i].is_alive(), "shown at the next report");

        let me = w.add_ship(1, 0, 0);
        w.ships[me].pos = Pos::from_pixels(8000, 8000);
        w.ships[me].energy = 1_000;
        let r = w.add_remote_ship(2, 0, 1);
        w.set_remote_state(r, &at(7900), 0);
        w.fire_remote(r, gun(), &mut Vec::new());
        let mut killed_at = None;
        for _ in 0..100 {
            let ev = w.step(&[ShipInput::default(); 3]);
            if ev
                .iter()
                .any(|e| matches!(e, Event::ShipKilled { ship: 1, .. }))
            {
                killed_at = Some(w.tick);
                break;
            }
        }
        let killed_at = killed_at.expect("killed");
        assert_eq!(
            w.ships[me].state,
            ShipState::Dead {
                respawn_tick: killed_at
            },
            "your own ship respawns at once"
        );
    }

    /// A ship killed while hidden (silent, or not seen yet) gets the same hide, so
    /// a report sent before the kill still can't show it; and it doesn't explode,
    /// since it wasn't shown.
    #[test]
    fn a_ship_killed_while_hidden_stays_hidden() {
        let mut w = world();
        let i = w.add_remote_ship(7, 2, 1);
        let mut ev = Vec::new();
        w.kill_ship(7, 3, &mut ev);
        assert!(ev.is_empty(), "no explosion for a ship not shown");
        w.step(&[]);
        w.set_remote_state(i, &at(8000), 3);
        assert!(!w.ships[i].is_alive());
    }

    /// A shot in a report that arrives during the hide leaves from where the
    /// report says, not from where the ship died.
    #[test]
    fn a_shot_during_the_hide_leaves_from_the_report() {
        let mut w = world();
        let i = w.add_remote_ship(7, 2, 1);
        w.set_remote_state(i, &at(8000), 0);
        w.kill_ship(7, 3, &mut Vec::new());
        w.step(&[]);
        w.set_remote_state(i, &at(9000), 0);
        assert!(!w.ships[i].is_alive());
        w.fire_remote(i, gun(), &mut Vec::new());
        let shot = w.projectiles.last().expect("fired").pos.pixels();
        assert!((shot.x - 9000).abs() < 40, "from x {}", shot.x);
    }

    /// A respawn time further ahead than any hide can be is from a game clock that
    /// has since moved back: it is taken as passed, not waited out.
    #[test]
    fn a_clock_moved_back_does_not_keep_a_ship_hidden() {
        let mut w = world();
        let i = w.add_remote_ship(7, 2, 1);
        w.set_remote_state(i, &at(8000), 0);
        w.kill_ship(7, 3, &mut Vec::new());
        w.tick = w.tick.wrapping_sub(5_000);
        w.set_remote_state(i, &at(8100), 0);
        assert!(w.ships[i].is_alive());
    }

    /// Your own ship, killed, respawns after the explosion and the enter delay, as
    /// other clients hide it for: sooner, it would be unseen for the difference.
    #[test]
    fn your_own_ship_respawns_after_the_explosion_and_the_enter_delay() {
        let mut w = world();
        w.settings.enter_delay = 100;
        let me = w.add_ship(1, 0, 0);
        w.ships[me].pos = Pos::from_pixels(8000, 8000);
        w.ships[me].energy = 1_000;
        let r = w.add_remote_ship(2, 0, 1);
        w.set_remote_state(r, &at(7900), 0);
        w.fire_remote(r, gun(), &mut Vec::new());
        let mut killed_at = None;
        for _ in 0..100 {
            let ev = w.step(&[ShipInput::default()]);
            if ev
                .iter()
                .any(|e| matches!(e, Event::ShipKilled { ship: 1, .. }))
            {
                killed_at = Some(w.tick);
                break;
            }
        }
        let killed_at = killed_at.expect("killed");
        assert_eq!(
            w.ships[me].state,
            ShipState::Dead {
                respawn_tick: killed_at + 100 + EXPLOSION_TICKS
            }
        );
    }

    /// Moving the clock during play moves when each remote ship was last heard and
    /// when a killed one may show again: a jump forward doesn't hide a ship just
    /// heard, and a jump back doesn't keep a silent one flying on.
    #[test]
    fn moving_the_clock_moves_the_remote_ships_timers() {
        let mut w = world();
        let i = w.add_remote_ship(7, 2, 1);
        let j = w.add_remote_ship(8, 2, 1);
        w.set_remote_state(i, &at(8000), 0);
        w.set_remote_state(j, &at(9000), 0);
        let killed_at = w.tick;
        w.kill_ship(8, 3, &mut Vec::new());

        // Forward 5000: 7 was heard just now; 8's hide ran out in the time
        // jumped over, and its next report shows it.
        w.move_clock(w.tick + 5_000);
        w.step(&[]);
        assert!(w.ships[i].is_alive());
        w.set_remote_state(j, &at(9100), 0);
        assert!(w.ships[j].is_alive(), "the hide is over");

        // Back 5000: 7's silence still counts from its last report.
        w.move_clock(w.tick - 5_000);
        while w.tick.wrapping_sub(killed_at) < SILENT_TICKS - 1 {
            w.step(&[]);
        }
        assert!(w.ships[i].is_alive(), "199 ticks of silence");
        w.step(&[]);
        assert!(!w.ships[i].is_alive(), "200");
    }

    /// A jump back leaves a killed ship hidden for the rest of its hide, measured
    /// on the moved clock.
    #[test]
    fn a_jump_back_keeps_the_rest_of_a_kill_hide() {
        let mut w = world();
        w.settings.enter_delay = 100;
        let j = w.add_remote_ship(8, 2, 1);
        w.set_remote_state(j, &at(9000), 0);
        w.kill_ship(8, 3, &mut Vec::new());
        for _ in 0..30 {
            w.step(&[]);
        }
        // 150 of the 180 left; the clock moves back 1000.
        w.move_clock(w.tick.wrapping_sub(1_000));
        for _ in 0..149 {
            w.step(&[]);
        }
        w.set_remote_state(j, &at(9100), 0);
        assert!(!w.ships[j].is_alive(), "one tick of the hide left");
        w.step(&[]);
        w.set_remote_state(j, &at(9100), 0);
        assert!(w.ships[j].is_alive());
    }

    /// Hidden for silence, a ship keeps its last velocity (it isn't moved), so a
    /// kill that follows still knows whether it was moving.
    #[test]
    fn a_silent_ship_keeps_its_last_velocity() {
        let mut w = world();
        let i = w.add_remote_ship(7, 2, 1);
        w.set_remote_state(
            i,
            &RemoteState {
                x_speed: 1000,
                ..at(8000)
            },
            0,
        );
        for _ in 0..SILENT_TICKS {
            w.step(&[]);
        }
        assert!(!w.ships[i].is_alive());
        assert_ne!(w.ships[i].vel, Vel::default());
        let at_hide = w.ships[i].pos;
        w.step(&[]);
        assert_eq!(w.ships[i].pos, at_hide, "not moved");
    }

    /// A report with the flash bit (a respawn) ends a kill hide early; one
    /// without it doesn't.
    #[test]
    fn a_flashing_report_ends_a_kill_hide() {
        let mut w = world();
        w.settings.enter_delay = 300;
        let i = w.add_remote_ship(7, 2, 1);
        w.set_remote_state(i, &at(8000), 0);
        w.kill_ship(7, 3, &mut Vec::new());
        for _ in 0..100 {
            w.step(&[]);
        }
        w.set_remote_state(i, &at(8100), 0);
        assert!(!w.ships[i].is_alive(), "no flash: still hidden");
        w.set_remote_state(
            i,
            &RemoteState {
                toggles: toggle::FLASH,
                ..at(6000)
            },
            0,
        );
        assert!(w.ships[i].is_alive(), "flash: back");
        assert_eq!(w.ships[i].pos.pixels(), Vec2::new(6000, 8000));
    }

    /// A flashing report sent before the kill (a warp just before dying), passed
    /// on after it, does not end the hide.
    #[test]
    fn a_flash_sent_before_the_kill_does_not_end_the_hide() {
        let mut w = world();
        w.settings.enter_delay = 300;
        let i = w.add_remote_ship(7, 2, 1);
        w.set_remote_state(i, &at(8000), 0);
        w.kill_ship(7, 3, &mut Vec::new());
        for _ in 0..10 {
            w.step(&[]);
        }
        // Stamped 30 ticks ago: 20 before the kill.
        w.place_remote(
            i,
            &RemoteState {
                toggles: toggle::FLASH,
                ..at(6000)
            },
            30,
            0,
        );
        assert!(!w.ships[i].is_alive());
    }

    /// A shot from a report not taken leaves from where that report says, and
    /// the ship stays where it was.
    #[test]
    fn a_shot_from_a_report_not_taken_leaves_from_the_report() {
        let mut w = world();
        let i = w.add_remote_ship(7, 2, 1);
        w.set_remote_state(i, &at(8000), 0);
        let before = w.ships[i].clone();
        w.fire_remote_from(i, &at(9000), 0, 0, gun(), &mut Vec::new());
        let shot = w.projectiles.last().expect("fired").pos.pixels();
        assert!((shot.x - 9000).abs() < 40, "from x {}", shot.x);
        assert_eq!(w.ships[i], before, "the ship is untouched");
    }
}
