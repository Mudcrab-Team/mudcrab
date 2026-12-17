use mlua::{Error, Function, Lua, Result, Table, VmState};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

pub const SOURCE: &str = include_str!("../../shared/src/papyrus_runtime.luau");

/// Instruction budget for script code (#645). Two limits apply:
///
/// - **Per entry:** the host calls [`ExecutionBudget::reset`] before every event, update and
///   resumed wait. A runaway call fails; a long session of short calls never does.
/// - **Per frame:** the entries since the last [`ExecutionBudget::begin_frame`] share one
///   total, so many events in one frame cannot add up to `N x` the per-entry allowance. An
///   entry that starts after the total is spent gets no interrupts and fails with the same
///   budget error. Retail slices script work across frames instead; this engine runs each
///   entry to the end, so it drops work over the guard and logs it.
#[derive(Clone, Debug)]
pub struct ExecutionBudget {
    remaining: Arc<AtomicU64>,
    /// What the last refill granted, to measure what that entry used.
    granted: Arc<AtomicU64>,
    /// What this frame's entries may still use.
    frame_remaining: Arc<AtomicU64>,
    /// Times the budget ran out since the host last refilled it.
    strikes: Arc<AtomicU64>,
    per_call: u64,
    frame_total: u64,
}

/// After a call runs out, the scheduler that catches the error needs a few interrupts of its
/// own. The VM grants this much, at most [`MAX_GRACE_REFILLS`] times per host refill, so a
/// script that catches the error and loops again still stops.
const GRACE_INTERRUPTS: u64 = 5_000;
const MAX_GRACE_REFILLS: u64 = 8;

impl ExecutionBudget {
    pub fn per_call(&self) -> u64 {
        self.per_call
    }

    pub fn frame_total(&self) -> u64 {
        self.frame_total
    }

    /// Charge the entry that just ran against the frame total.
    fn account(&self) {
        let granted = self.granted.load(Ordering::Relaxed);
        // An entry that ran out used everything it was granted; its `remaining` was then
        // topped up with grace interrupts and says nothing about its use.
        let used = if self.strikes.load(Ordering::Relaxed) > 0 {
            granted
        } else {
            granted.saturating_sub(self.remaining.load(Ordering::Relaxed))
        };
        let _ = self
            .frame_remaining
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                Some(left.saturating_sub(used))
            });
    }

    /// Start a new frame: the frame total is whole again.
    pub fn begin_frame(&self) {
        self.account();
        self.strikes.store(0, Ordering::Relaxed);
        self.frame_remaining
            .store(self.frame_total, Ordering::Relaxed);
        self.granted
            .store(self.remaining.load(Ordering::Relaxed), Ordering::Relaxed);
    }

    /// Refill the counter for the next entry: the per-call allowance, or what is left of the
    /// frame total when that is smaller.
    pub fn reset(&self) {
        self.account();
        self.strikes.store(0, Ordering::Relaxed);
        let grant = self
            .per_call
            .min(self.frame_remaining.load(Ordering::Relaxed));
        self.granted.store(grant, Ordering::Relaxed);
        self.remaining.store(grant, Ordering::Relaxed);
    }

    /// Interrupts left before the current call fails.
    pub fn remaining(&self) -> u64 {
        self.remaining.load(Ordering::Relaxed)
    }

    /// What the rest of this frame's entries may still use.
    pub fn frame_remaining(&self) -> u64 {
        self.frame_remaining.load(Ordering::Relaxed)
    }
}

/// Production defaults. These are engineering guards, not retail values, because the private
/// retail registry has no Papyrus rows and the third-party VM notes only describe time slicing.
/// The whole VM may hold 64 MiB; one script entry may use 2,000,000 interrupts; all entries
/// in one frame may use 10,000,000. They are named here so tests and the engine do not
/// scatter the numbers.
pub const DEFAULT_MEMORY_LIMIT: usize = 64 * 1024 * 1024;
pub const DEFAULT_CALL_BUDGET: u64 = 2_000_000;
pub const DEFAULT_FRAME_BUDGET: u64 = 10_000_000;

/// A sandboxed VM and the handle that refills its per-call budget, with no frame total.
pub fn new_sandboxed_vm(
    memory_limit: usize,
    per_call_budget: u64,
) -> Result<(Lua, ExecutionBudget)> {
    new_sandboxed_vm_with_frame(memory_limit, per_call_budget, u64::MAX)
}

/// A sandboxed VM with a per-call allowance and a total per frame.
pub fn new_sandboxed_vm_with_frame(
    memory_limit: usize,
    per_call_budget: u64,
    frame_budget: u64,
) -> Result<(Lua, ExecutionBudget)> {
    let lua = Lua::new();
    lua.set_memory_limit(memory_limit)?;
    lua.sandbox(true)?;
    // The first grant respects the frame total too, as every later refill does.
    let first_grant = per_call_budget.min(frame_budget);
    let budget = ExecutionBudget {
        remaining: Arc::new(AtomicU64::new(first_grant)),
        granted: Arc::new(AtomicU64::new(first_grant)),
        frame_remaining: Arc::new(AtomicU64::new(frame_budget)),
        strikes: Arc::new(AtomicU64::new(0)),
        per_call: per_call_budget,
        frame_total: frame_budget,
    };
    let remaining = budget.remaining.clone();
    let strikes = budget.strikes.clone();
    lua.set_interrupt(move |_| {
        let exhausted = remaining
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                value.checked_sub(1)
            })
            .is_err();
        if exhausted {
            if strikes.fetch_add(1, Ordering::Relaxed) < MAX_GRACE_REFILLS {
                remaining.store(GRACE_INTERRUPTS.min(per_call_budget), Ordering::Relaxed);
            }
            Err(Error::RuntimeError(
                "Papyrus script execution budget exceeded".into(),
            ))
        } else {
            Ok(VmState::Continue)
        }
    });
    Ok((lua, budget))
}

/// A sandboxed VM whose budget the caller never refills. Kept for the small tests that run
/// one call; the engine uses [`new_sandboxed_vm`].
pub fn new_sandboxed_lua(memory_limit: usize, interrupt_budget: u64) -> Result<Lua> {
    new_sandboxed_vm(memory_limit, interrupt_budget).map(|(lua, _)| lua)
}

pub fn load_runtime(lua: &Lua) -> Result<Table> {
    let module: Table = lua.load(SOURCE).set_name("@papyrus_runtime.luau").eval()?;
    module.get::<Function>("new")?.call(())
}

/// Registers a class through the shared case-insensitive Papyrus name resolver.
pub fn register_class(runtime: &Table, name: &str, class: Table) -> Result<()> {
    let register: Function = runtime.get("register_class")?;
    register.call((runtime.clone(), name, class))
}

/// Registers native names with the same case-insensitive policy as emitted calls.
pub fn register_native(
    runtime: &Table,
    class_name: &str,
    function_name: &str,
    callback: Function,
) -> Result<()> {
    let register: Function = runtime.get("register_native")?;
    register.call((runtime.clone(), class_name, function_name, callback))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_executes_calls_properties_arrays_and_natives() {
        let lua = new_sandboxed_lua(8 * 1024 * 1024, 10_000).unwrap();
        let runtime = load_runtime(&lua).unwrap();
        let class: Table = lua
            .load(
                r#"return {
                    __name = "Test",
                    Add = function(self, a, b) return a + b end,
                    get_Value = function(self) return self.value end,
                    set_Value = function(self, value) self.value = value end,
                }"#,
            )
            .eval()
            .unwrap();
        register_class(&runtime, "Test", class.clone()).unwrap();
        let call_method: Function = runtime.get("call_method").unwrap();
        let args = lua.create_sequence_from([2, 3]).unwrap();
        let sum: i64 = call_method
            .call((runtime.clone(), class.clone(), "Add", args))
            .unwrap();
        assert_eq!(sum, 5);

        let find: Function = runtime.get("array_find").unwrap();
        let values = lua.create_sequence_from([10, 20, 30]).unwrap();
        let index: i64 = find.call((runtime.clone(), values, 20, 0)).unwrap();
        assert_eq!(index, 1);

        let cast: Function = runtime.get("cast").unwrap();
        let int_val: i64 = cast.call((runtime.clone(), true, "int")).unwrap();
        assert_eq!(int_val, 1);
        let float_val: f64 = cast.call((runtime.clone(), true, "float")).unwrap();
        assert_eq!(float_val, 1.0);

        let native = lua
            .create_function(|_, (_target, value): (Table, i64)| Ok(value * 2))
            .unwrap();
        register_native(&runtime, "Test", "Double", native).unwrap();
        let invoke: Function = runtime.get("native").unwrap();
        let args = lua.create_sequence_from([21]).unwrap();
        let doubled: i64 = invoke.call((runtime, class, "Double", args)).unwrap();
        assert_eq!(doubled, 42);
    }

    /// Rust registrations retain host tables and resolve names independently of their spelling.
    #[test]
    fn fixed_length_arrays_keep_none_slots_and_reject_out_of_range_access() {
        let lua = Lua::new();
        let runtime = load_runtime(&lua).unwrap();
        lua.load(
            r#"
            local rt = ...
            local array = rt:array_create(5, "ObjectReference[]")
            assert(rt:array_length(array) == 5)
            assert(rt:array_find(array, nil) == 0)
            assert(rt:array_rfind(array, nil) == 4)
            rt:array_set(array, 1, "first")
            rt:array_set(array, 3, "last")
            assert(rt:array_get(array, 0) == nil)
            assert(rt:array_get(array, 2) == nil)
            assert(rt:array_get(array, 4) == nil)
            assert(rt:array_find(array, "last") == 3)
            assert(rt:array_rfind(array, "first") == 1)
            assert(rt:array_find(array, nil, 1) == 2)
            assert(rt:array_rfind(array, nil, 3) == 2)
            assert(rt:array_get(array, -1, "ObjectReference") == nil)
            assert(rt:array_get(array, 5, "Int") == 0)
            rt:array_set(array, -1, "invalid")
            rt:array_set(array, 5, "invalid")
            assert(#rt.messages == 4)
            for _, message in rt.messages do
                assert(message.level == "error")
            end
            assert(rawget(array, 0) == nil and rawget(array, 6) == nil)
            assert(rt:array_length(array) == 5)
            assert(rt:array_length(nil) == 0)
            assert(rt:array_find(nil, nil) == -1)
            assert(rt:array_rfind(nil, nil) == -1)

            for _, case in {{"Int[]", 0}, {"Float[]", 0}, {"Bool[]", false}, {"String[]", ""}} do
                local primitive = rt:array_create(3, case[1])
                assert(rt:array_length(primitive) == 3)
                assert(rt:array_get(primitive, 2) == case[2])
            end

            local before = #rt.messages
            assert(rt:array_create(-1, "Int[]") == nil)
            assert(rt:array_get(nil, 0, "Int") == 0)
            rt:array_set(nil, 0, 1)
            assert(#rt.messages == before + 3)
            "#,
        )
        .call::<()>(runtime)
        .unwrap();
    }

    #[test]
    fn guard_runtime_array_helpers_never_use_hash_length() {
        let start = SOURCE
            .find("function Runtime:array_create")
            .expect("array_create in papyrus_runtime.luau");
        let end = SOURCE[start..]
            .find("\n-- ")
            .map(|offset| start + offset)
            .unwrap_or(SOURCE.len());
        let array_section = &SOURCE[start..end];
        assert!(
            !array_section.contains('#'),
            "Papyrus array runtime helpers must not use `#`:\n{array_section}"
        );
    }

    #[test]
    fn random_sparse_arrays_match_dense_search_oracle() {
        let lua = Lua::new();
        let runtime = load_runtime(&lua).unwrap();
        lua.load(
            r#"
            local rt = ...
            local seed = 1107
            local function random(bound)
                seed = (seed * 48271) % 2147483647
                return seed % bound
            end

            for _ = 1, 256 do
                local length = random(225)
                local array = rt:array_create(length, "ObjectReference[]")
                local expected = {}
                for index = 0, length - 1 do
                    local code = random(4)
                    expected[index + 1] = code
                    if code ~= 0 then rt:array_set(array, index, code) end
                end
                assert(rt:array_length(array) == length)
                for index = 0, length - 1 do
                    assert((rt:array_get(array, index) or 0) == expected[index + 1])
                end
                for code = 0, 4 do
                    local first, last = -1, -1
                    for index, item in ipairs(expected) do
                        if item == code then
                            if first == -1 then first = index - 1 end
                            last = index - 1
                        end
                    end
                    local value
                    if code ~= 0 then value = code end
                    assert(rt:array_find(array, value) == first)
                    assert(rt:array_rfind(array, value) == last)
                end
            end
            "#,
        )
        .call::<()>(runtime)
        .unwrap();
    }

    #[test]
    fn math_static_calls_handle_negative_rounding_and_powers() {
        let lua = Lua::new();
        let runtime = load_runtime(&lua).unwrap();
        lua.load(
            r#"
            local rt = ...
            -- Mirror emitted global native wrappers, including the per-call runtime.
            local class = { __name = "Math" }
            for _, name in ipairs({"Abs", "Ceiling", "Floor", "Pow", "Sqrt"}) do
                class[name] = function(self, ...)
                    return self.__runtime:native(self, name, {...})
                end
            end
            rt:register_class("Math", class)
            assert(rt:call_static("Math", "Abs", {-2.75}) == 2.75)
            assert(rt:call_static("Math", "Ceiling", {-2.75}) == -2)
            assert(rt:call_static("Math", "Floor", {-2.25}) == -3)
            assert(rt:call_static("mAtH", "pOw", {2, 3}) == 8)
            assert(rt:call_static("Math", "Sqrt", {6.25}) == 2.5)
            "#,
        )
        .call::<()>(runtime)
        .unwrap();
    }

    #[test]
    fn math_natives_use_degrees_for_trig_inputs_and_inverse_results() {
        let lua = Lua::new();
        let runtime = load_runtime(&lua).unwrap();
        lua.load(
            r#"
            local rt = ...
            local target = { __name = "mAtH" }
            local function check(name, input, expected)
                local actual = rt:native(target, name, {input})
                assert(math.abs(actual - expected) < 1e-6, name .. " returned " .. tostring(actual))
            end
            check("DegreesToRadians", 90, math.pi / 2)
            check("RadiansToDegrees", -math.pi, -180)
            check("sIn", 30, 0.5)
            check("Cos", 120, -0.5)
            check("Tan", -45, -1)
            check("Asin", -0.5, -30)
            check("Acos", -0.5, 120)
            check("Atan", 1, 45)
            "#,
        )
        .call::<()>(runtime)
        .unwrap();
    }

    #[test]
    fn utility_random_calls_respect_bounds_and_signed_integer_width() {
        let lua = new_sandboxed_lua(8 * 1024 * 1024, 100_000).unwrap();
        let runtime = load_runtime(&lua).unwrap();
        lua.load(
            r#"
            local rt = ...
            local class = { __name = "Utility" }
            for _, name in ipairs({"RandomInt", "RandomFloat"}) do
                class[name] = function(self, a, b)
                    return self.__runtime:native(self, name, {a, b})
                end
            end
            rt:register_class("Utility", class)
            local function draw(name, a, b)
                return rt:call_static("utility", name, {a, b})
            end
            math.randomseed(42)
            assert(draw("RandomInt", -4, -4) == -4)
            assert(draw("RandomFloat", 1.25, 1.25) == 1.25)
            local seen = {}
            local minFloat, maxFloat = math.huge, -math.huge
            for _ = 1, 64 do
                local n = draw("RandomInt", -1, -3)
                assert(n >= -3 and n <= -1 and n == math.floor(n))
                seen[n] = true
                local wide = draw("RandomInt", -2147483648, 2147483647)
                assert(wide >= -2147483648 and wide <= 2147483647 and wide == math.floor(wide))
                local f = draw("RandomFloat", -0.75, 0.25)
                assert(f >= -0.75 and f <= 0.25)
                minFloat, maxFloat = math.min(minFloat, f), math.max(maxFloat, f)
                local reversed = draw("RandomFloat", 4.5, 2.5)
                assert(reversed >= 2.5 and reversed <= 4.5)
            end
            assert(minFloat < -0.25 and maxFloat > -0.25)
            assert(seen[-3] and seen[-2] and seen[-1])
            "#,
        )
        .call::<()>(runtime)
        .unwrap();
    }

    #[test]
    fn host_registration_resolves_mixed_case_names() {
        let lua = new_sandboxed_lua(8 * 1024 * 1024, 10_000).unwrap();
        let runtime = load_runtime(&lua).unwrap();
        let class: Table = lua
            .load(
                r#"return {
            __name = 'HostClass', __parent = '', __autoState = '', Flag = false,
            ['Busy::Value'] = function(self) return 47 end,
            Value = function(self) return 11 end,
            get_Counter = function(self) return self.counter end,
            set_Counter = function(self, value) self.counter = value end,
        }"#,
            )
            .eval()
            .unwrap();
        register_class(&runtime, "HOSTCLASS", class.clone()).unwrap();
        let callback = lua
            .create_function(|_, (_target, value): (Table, i64)| Ok(value + 3))
            .unwrap();
        register_native(&runtime, "hostclass", "DOUBLE", callback).unwrap();
        lua.globals().set("rt", runtime).unwrap();
        lua.globals().set("Class", class).unwrap();
        lua.load(
            r#"
            assert(rt:resolve_identifier(nil, 'hOsTcLaSs') == Class)
            local a = setmetatable({}, { __index = Class })
            rt:call_method(a, 'gOtOsTaTe', {'bUsY'})
            assert(rt:call_method(a, 'gEtStAtE', {}) == 'bUsY')
            assert(rt:call_method(a, 'vAlUe', {}) == 47)
            assert(rt:native(a, 'dOuBlE', {70}) == 73)
            assert(rt:call_static('hostclass', 'VALUE', {}) == 11)
            rt:set_property(a, 'COUNTER', 89)
            assert(rt:get_property(a, 'counter') == 89)
            rt:set_property(a, 'FLAG', true)
            assert(a.Flag == true and a.FLAG == nil and Class.Flag == false)
            assert(Class['Busy::Value'] ~= nil and Class.Value ~= nil, 'host keys retained')
        "#,
        )
        .exec()
        .unwrap();
    }

    #[test]
    fn sandbox_stops_unbounded_scripts() {
        let lua = new_sandboxed_lua(2 * 1024 * 1024, 10).unwrap();
        let error = lua.load("while true do end").exec().unwrap_err();
        assert!(error.to_string().contains("budget exceeded"));
    }

    /// Two calls that each use 60% of the allowance both succeed once the host refills the
    /// budget between them. A single runaway call still fails. Without the refill the second
    /// call fails, which is what a long session did before the budget reset (#645).
    #[test]
    fn the_budget_refills_for_each_call_and_still_stops_a_runaway() {
        let work = "return function(n) local x = 0 for i = 1, n do x = x + i end return x end";
        // Measure what a fixed amount of work costs.
        let (lua, budget) = new_sandboxed_vm(2 * 1024 * 1024, 1_000_000).unwrap();
        let function: Function = lua.load(work).eval().unwrap();
        function.call::<i64>(10_000).unwrap();
        let cost = budget.per_call() - budget.remaining();
        assert!(cost > 100, "the interrupt counted {cost} for the work");

        // An allowance of cost / 0.6: each call uses 60%.
        let (lua, budget) = new_sandboxed_vm(2 * 1024 * 1024, cost * 10 / 6).unwrap();
        let function: Function = lua.load(work).eval().unwrap();
        function.call::<i64>(10_000).unwrap();
        budget.reset();
        function.call::<i64>(10_000).unwrap();
        budget.reset();
        let runaway = function.call::<i64>(1_000_000).unwrap_err();
        assert!(runaway.to_string().contains("budget exceeded"));
        // The failed call left no debt: after a refill the VM runs normally again.
        budget.reset();
        function.call::<i64>(10_000).unwrap();

        // The same two calls with no refill: the second one fails.
        let (lua, _budget) = new_sandboxed_vm(2 * 1024 * 1024, cost * 10 / 6).unwrap();
        let function: Function = lua.load(work).eval().unwrap();
        function.call::<i64>(10_000).unwrap();
        let second = function.call::<i64>(10_000).unwrap_err();
        assert!(second.to_string().contains("budget exceeded"));
    }

    /// Entries in one frame share a total: the entry that starts after it is spent fails,
    /// and a new frame makes it whole again.
    #[test]
    fn a_frame_total_limits_many_entries_and_a_new_frame_refills_it() {
        let work = "return function(n) local x = 0 for i = 1, n do x = x + i end return x end";
        let (lua, budget) = new_sandboxed_vm(2 * 1024 * 1024, 1_000_000).unwrap();
        let function: Function = lua.load(work).eval().unwrap();
        function.call::<i64>(10_000).unwrap();
        let cost = budget.per_call() - budget.remaining();

        // Each entry may use 5x the work, but the frame total allows about 2.5 entries.
        let (lua, budget) =
            new_sandboxed_vm_with_frame(2 * 1024 * 1024, cost * 5, cost * 5 / 2).unwrap();
        let function: Function = lua.load(work).eval().unwrap();
        budget.begin_frame();
        let mut results = Vec::new();
        for _ in 0..4 {
            budget.reset();
            results.push(function.call::<i64>(10_000).is_ok());
        }
        assert_eq!(results, vec![true, true, false, false], "{results:?}");
        assert_eq!(budget.frame_remaining(), 0);

        budget.begin_frame();
        budget.reset();
        function.call::<i64>(10_000).unwrap();
    }
}
