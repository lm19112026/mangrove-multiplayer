//! The vehicle proxies: the cars of the session.
//!
//! The server owns the rules (spawn, enter, exit, the hand-over to
//! the nearest passenger, `OwnerChanged`); this module keeps the client
//! side: one car entity per `net_id`, its owner, and its last position.
//! Every received `VehicleState` corrects the car's transform toward the
//! server state (v1 writes it directly; the input fields come
//! later). The driver's own car goes out through
//! `tick::Ticker::send_vehicle` once the chain's vehicle address exists;
//! until then nothing is sent — the same placeholder pattern as
//! the local player's send.
//!
//! The game writes go through the [`CarBackend`] trait, like the ped
//! proxies' [`crate::proxies::PedBackend`]; [`NativeBackend`] implements
//! it with the config's `create_vehicle`/`set_vehicle_transform` RVAs.

use std::collections::HashMap;

use mm_protocol::{NetId, VehicleState, quant};

use crate::proxies::NativeBackend;

/// One session car.
#[derive(Clone, Copy, Debug)]
struct Car {
    handle: u64,
    /// The owner per the server's `OwnerChanged`; `None` when the server
    /// holds the last state (the driver left, no passenger took over).
    owner: Option<NetId>,
    /// The last written position (m); the transform correction anchors.
    pos: [f32; 3],
}

/// The game writes one car needs.
pub trait CarBackend {
    /// Spawns a car; `None` when the native is missing or the call failed.
    fn spawn_car(&mut self, model: u32, pos: [f32; 3], heading: f32) -> Option<u64>;
    /// Writes the car's position (the transform correction, v1).
    fn set_car_transform(&mut self, car: u64, pos: [f32; 3]);
}

impl CarBackend for NativeBackend {
    fn spawn_car(&mut self, model: u32, pos: [f32; 3], heading: f32) -> Option<u64> {
        let rva = self.rva("create_vehicle", self.cfg.create_vehicle)?;
        let mut slots = [0u64; 32];
        slots[0] = u64::from(model);
        for (slot, value) in slots[1..4].iter_mut().zip(pos) {
            *slot = f32::to_bits(value) as u64;
        }
        slots[4] = f32::to_bits(heading) as u64;
        self.call(rva, 5, &slots)
    }

    fn set_car_transform(&mut self, car: u64, pos: [f32; 3]) {
        let Some(rva) = self.rva("set_vehicle_transform", self.cfg.set_vehicle_transform) else {
            return;
        };
        let mut slots = [0u64; 32];
        slots[0] = car;
        for (slot, value) in slots[1..4].iter_mut().zip(pos) {
            *slot = f32::to_bits(value) as u64;
        }
        let _ = self.call(rva, 4, &slots);
    }
}

/// The cars of the session.
#[derive(Default)]
pub struct VehicleProxies {
    cars: HashMap<NetId, Car>,
}

impl VehicleProxies {
    pub fn new() -> Self {
        Self::default()
    }

    /// `SpawnVehicle`: the car entity appears (the owner is the sender per
    /// the server rule; the message carries it).
    pub fn on_spawn(
        &mut self,
        backend: &mut dyn CarBackend,
        net_id: NetId,
        model: u32,
        pos: [i32; 3],
        heading: u16,
        owner: NetId,
    ) {
        if self.cars.contains_key(&net_id) {
            return;
        }
        let pos_m = [
            quant::pos_from_i32(pos[0]),
            quant::pos_from_i32(pos[1]),
            quant::pos_from_i32(pos[2]),
        ];
        let heading_rad = quant::heading_from_u16(heading);
        let Some(handle) = backend.spawn_car(model, pos_m, heading_rad) else {
            return;
        };
        self.cars.insert(
            net_id,
            Car {
                handle,
                owner: Some(owner),
                pos: pos_m,
            },
        );
    }

    /// `EnterVehicle`: the driver seat hands the car to the player (the
    /// server's `enter` rule, mirrored; `OwnerChanged` follows anyway).
    pub fn on_enter(&mut self, player: NetId, vehicle: NetId, seat: u8) {
        if seat == 0
            && let Some(car) = self.cars.get_mut(&vehicle)
            && car.owner.is_none()
        {
            car.owner = Some(player);
        }
    }

    /// `ExitVehicle`: the owner left; until `OwnerChanged` arrives the car
    /// looks ownerless (the server holds the last state when no passenger
    /// took over).
    pub fn on_exit(&mut self, player: NetId, vehicle: NetId) {
        if let Some(car) = self.cars.get_mut(&vehicle)
            && car.owner == Some(player)
        {
            car.owner = None;
        }
    }

    /// `OwnerChanged`: the hand-over rule's result.
    pub fn on_owner(&mut self, vehicle: NetId, owner: Option<NetId>) {
        if let Some(car) = self.cars.get_mut(&vehicle) {
            car.owner = owner;
        }
    }

    /// A received `VehicleState`: correct the car's transform toward the
    /// server state (v1: write it directly).
    pub fn apply_state(&mut self, backend: &mut dyn CarBackend, s: &VehicleState) {
        let Some(car) = self.cars.get_mut(&s.net_id) else {
            return;
        };
        let pos = [
            quant::pos_from_i32(s.pos[0]),
            quant::pos_from_i32(s.pos[1]),
            quant::pos_from_i32(s.pos[2]),
        ];
        backend.set_car_transform(car.handle, pos);
        car.pos = pos;
    }

    /// Every snapshot's vehicles (the tick calls this once per snapshot).
    pub fn apply_all(&mut self, backend: &mut dyn CarBackend, states: &[VehicleState]) {
        for s in states {
            self.apply_state(backend, s);
        }
    }

    /// The car `net_id` owns (the driver's own car; `send_vehicle` needs
    /// it). `None` when the player owns nothing.
    pub fn owned_by(&self, net_id: NetId) -> Option<NetId> {
        self.cars
            .iter()
            .find(|(_, c)| c.owner == Some(net_id))
            .map(|(id, _)| *id)
    }

    /// The car count (the overlay and the tests).
    pub fn len(&self) -> usize {
        self.cars.len()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// Records the car calls; handles are spawn-ordered counters.
    #[derive(Default)]
    struct Recording {
        spawned: Vec<(u32, [f32; 3], f32)>,
        transforms: Vec<(u64, [f32; 3])>,
        next: u64,
    }

    impl CarBackend for Recording {
        fn spawn_car(&mut self, model: u32, pos: [f32; 3], heading: f32) -> Option<u64> {
            self.next += 1;
            self.spawned.push((model, pos, heading));
            Some(self.next)
        }
        fn set_car_transform(&mut self, car: u64, pos: [f32; 3]) {
            self.transforms.push((car, pos));
        }
    }

    // The ped half of the same backend is exercised in `proxies`' tests;
    // only the car half matters here.

    fn state(net_id: NetId, x_mm: i32) -> VehicleState {
        VehicleState {
            net_id,
            seq: 1,
            tick: 0,
            model: 0,
            pos: [x_mm, 0, 0],
            rot: [0; 4],
            vel: [0; 3],
            throttle: 0,
            brake: 0,
            steer: 0,
            handbrake: false,
            doors: 0,
            damage: 0,
        }
    }

    /// `SpawnVehicle` spawns one car with the model and the owner; a
    /// duplicate does not spawn twice.
    #[test]
    fn spawn_records_model_and_owner() {
        let mut backend = Recording::default();
        let mut cars = VehicleProxies::new();
        cars.on_spawn(&mut backend, 9, 0xCAFE, [1000, 2000, 0], 16384, 3);
        assert_eq!(backend.spawned.len(), 1);
        let (model, pos, heading) = backend.spawned[0];
        assert_eq!(model, 0xCAFE);
        assert_eq!(pos, [1.0, 2.0, 0.0]);
        // 16384 = a quarter turn in u16 heading.
        assert!((heading - std::f32::consts::FRAC_PI_2).abs() < 1e-3);
        assert_eq!(cars.len(), 1);
        cars.on_spawn(&mut backend, 9, 0xCAFE, [0, 0, 0], 0, 3);
        assert_eq!(backend.spawned.len(), 1);
        assert_eq!(cars.owned_by(3), Some(9));
    }

    /// A received state corrects the transform toward the server position.
    #[test]
    fn state_corrects_the_transform() {
        let mut backend = Recording::default();
        let mut cars = VehicleProxies::new();
        cars.on_spawn(&mut backend, 9, 0, [0, 0, 0], 0, 1);
        cars.apply_state(&mut backend, &state(9, 5500));
        assert_eq!(backend.transforms.last(), Some(&(1, [5.5, 0.0, 0.0])));
        // An unknown car writes nothing.
        cars.apply_state(&mut backend, &state(10, 100));
        assert_eq!(backend.transforms.len(), 1);
        cars.apply_all(&mut backend, &[state(9, 6000), state(10, 100)]);
        assert_eq!(backend.transforms.last(), Some(&(1, [6.0, 0.0, 0.0])));
        assert_eq!(backend.transforms.len(), 2);
    }

    /// The ownership rules: enter hands an ownerless car to the driver,
    /// exit drops the owner, `OwnerChanged` rebinds.
    #[test]
    fn ownership_rules() {
        let mut backend = Recording::default();
        let mut cars = VehicleProxies::new();
        cars.on_spawn(&mut backend, 9, 0, [0, 0, 0], 0, 1);
        cars.on_owner(9, None);
        assert_eq!(cars.owned_by(1), None);
        assert_eq!(cars.owned_by(2), None);
        // The driver seat takes an ownerless car (seat 0 only).
        cars.on_enter(2, 9, 1);
        assert_eq!(cars.owned_by(2), None);
        cars.on_enter(2, 9, 0);
        assert_eq!(cars.owned_by(2), Some(9));
        // The owner's exit leaves it ownerless until the server says who.
        cars.on_exit(2, 9);
        assert_eq!(cars.owned_by(2), None);
        // A passenger's exit changes nothing.
        cars.on_owner(9, Some(3));
        cars.on_exit(2, 9);
        assert_eq!(cars.owned_by(3), Some(9));
    }

    /// A backend with the vehicle RVAs at 0 spawns nothing and logs once.
    #[test]
    fn zero_rvas_spawn_no_car() {
        use crate::proxies::NativesConfig;
        let mut backend = NativeBackend::new(NativesConfig::default(), None);
        let mut cars = VehicleProxies::new();
        cars.on_spawn(&mut backend, 1, 5, [0, 0, 0], 0, 1);
        assert_eq!(cars.len(), 0);
        assert!(backend.logged.contains("create_vehicle"));
    }
}
