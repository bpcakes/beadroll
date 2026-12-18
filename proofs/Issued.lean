import Std

namespace Issued

variable {Key Local Global Event Change : Type} [DecidableEq Key]

structure Edit (Key Change : Type) where
  key : Key
  change : Change

abbrev Store (Key Local : Type) := Key → Local
abbrev Snapshot (Global Key Local : Type) := Global × Store Key Local

-- A serial event first updates the shared state and may then update one
-- issue. The shared pass assigns actor labels and absolute comment numbers.
variable (plan : Global → Event → Global × Option (Edit Key Change))
variable (update : Change → Local → Local)

def write (s : Store Key Local) (edit : Edit Key Change) : Store Key Local :=
  fun key => if key = edit.key then update edit.change (s key) else s key

def step (s : Snapshot Global Key Local) (event : Event) : Snapshot Global Key Local :=
  let (g, edit) := plan s.1 event
  (g, match edit with
      | none => s.2
      | some e => write update s.2 e)

def reference (s : Snapshot Global Key Local) (events : List Event) :=
  events.foldl (step plan update) s

def scan (g : Global) : List Event → Global × List (Edit Key Change)
  | [] => (g, [])
  | event :: events =>
    let (next, edit) := plan g event
    let (done, rest) := scan next events
    (done, edit.toList ++ rest)

theorem split_passes (g : Global) (s : Store Key Local) (events : List Event) :
    let (done, edits) := scan plan g events
    (done, edits.foldl (write update) s) = reference plan update (g, s) events := by
  induction events generalizing g s with
  | nil => rfl
  | cons event events ih =>
    rcases eq : plan g event with ⟨next, edit⟩
    cases edit with
    | none => simpa [scan, eq, reference, step] using ih next s
    | some e => simpa [scan, eq, reference, step] using ih next (write update s e)

variable {n : Nat} (route : Key → Fin n)

def assigned (i : Fin n) (key : Key) := decide (route key = i)

def editsFor (i : Fin n) (xs : List (Edit Key Change)) :=
  xs.filter fun e => assigned route i e.key

theorem pointwise (key : Key) (xs : List (Edit Key Change)) (s t : Store Key Local)
    (same : s key = t key) :
    xs.foldl (write update) s key = xs.foldl (write update) t key := by
  induction xs generalizing s t with
  | nil => exact same
  | cons e xs ih =>
    simp only [List.foldl_cons]
    apply ih
    simp [write, same]

-- Projecting the entire history to one lane preserves every result
-- belonging to that lane, even for interleaved writes to the same issue.
theorem projected (key : Key) (s : Store Key Local) (xs : List (Edit Key Change)) :
    (editsFor route (route key) xs).foldl (write update) s key =
      xs.foldl (write update) s key := by
  unfold editsFor
  induction xs generalizing s with
  | nil => rfl
  | cons e xs ih =>
    by_cases h : route e.key = route key
    · simp [assigned, h, ih] at *
    · have diff : key ≠ e.key := fun q => h (congrArg route q.symm)
      have miss : assigned route (route key) e.key = false := by simp [assigned, h]
      simp only [List.filter_cons, miss, Bool.false_eq_true, ite_false, List.foldl_cons]
      rw [ih]
      exact pointwise update key xs _ _ (by simp [write, diff])

abbrev Records (Key Local : Type) := List (Key × Local)

def rows (order : List Key) (s : Store Key Local) :=
  order.map fun k => (k, s k)

def queues (order : List Key) (s : Store Key Local) (i : Fin n) :=
  rows (order.filter (assigned route i)) s

def lane (order : List Key) (s : Store Key Local) (xs : List (Edit Key Change)) (i : Fin n) :=
  queues route order ((editsFor route i xs).foldl (write update) s) i

theorem lane_eq (order : List Key) (s : Store Key Local) (xs : List (Edit Key Change)) (i : Fin n) :
    lane update route order s xs i = queues route order (xs.foldl (write update) s) i := by
  unfold lane queues rows
  apply List.map_congr_left
  intro key member
  have found := (List.mem_filter.mp member).2
  have matchKey : route key = i := by simpa [assigned] using found
  subst i
  rw [projected]

def gather : List Key → (Fin n → Records Key Local) → Option (Records Key Local)
  | [], _ => some []
  | k :: ks, qs => do
    let i := route k
    let record :: tail := qs i | none
    guard (record.1 = k)
    let rest ← gather ks (fun j => if i = j then tail else qs j)
    return record :: rest

theorem gather_eq (order : List Key) (s : Store Key Local) :
    gather route order (queues route order s) = some (rows order s) := by
  induction order with
  | nil => rfl
  | cons k ks ih =>
    have front : queues route (k :: ks) s (route k) =
        (k, s k) :: queues route ks s (route k) := by
      simp [queues, rows, assigned]
    have pop : (fun i => if route k = i then queues route ks s (route k)
        else queues route (k :: ks) s i) = queues route ks s := by
      funext i
      by_cases h : route k = i
      · subst i; simp
      · simp [queues, rows, assigned, h]
    simp only [gather, front, pop, ih]
    simp [rows, guard]

variable (started : Fin n → Bool)

def submit (work : Fin n → Records Key Local) (i : Fin n) :=
  if started i then some (Task.spawn fun _ => work i) else none

def finish (work : Fin n → Records Key Local)
    (jobs : Vector (Option (Task (Records Key Local))) n) (i : Fin n) :=
  match jobs[i.val] with
  | some t => t.get
  | none => work i

omit [DecidableEq Key] in
theorem finish_submit (work : Fin n → Records Key Local) :
    finish work (Vector.ofFn (submit started work)) = work := by
  funext i
  cases i with
  | mk i hi =>
    cases eq : started ⟨i, hi⟩ <;> simp only [finish, Vector.getElem_ofFn, submit, eq] <;> rfl

def parallel (order : List Key) (s : Store Key Local) (xs : List (Edit Key Change)) :=
  let work := lane update route order s xs
  let jobs := Vector.ofFn (submit started work)
  gather route order (finish work jobs)

theorem parallel_eq (order : List Key) (s : Store Key Local) (xs : List (Edit Key Change)) :
    parallel update route started order s xs =
      some (rows order (xs.foldl (write update) s)) := by
  simp only [parallel, finish_submit, funext (lane_eq update route order s xs), gather_eq]

variable (order : Global → List Key)

def output (s : Snapshot Global Key Local) := (s.1, rows (order s.1) s.2)

def fast (s : Snapshot Global Key Local) (events : List Event) := do
  let (done, xs) := scan plan s.1 events
  let issues ← parallel update route started (order done) s.2 xs
  return (done, issues)

theorem fast_eq_reference (s : Snapshot Global Key Local) (events : List Event) :
    fast plan update route started order s events =
      some (output order (reference plan update s events)) := by
  obtain ⟨g, issues⟩ := s
  rw [← split_passes]
  simp [fast, parallel_eq, output]

-- Only accepted histories have the local transition rule at every step.
-- A fallback can handle arbitrary cross-issue effects.
variable (fullStep : Snapshot Global Key Local → Event → Snapshot Global Key Local)

def eligible (s : Snapshot Global Key Local) : List Event → Prop
  | [] => True
  | e :: es => fullStep s e = step plan update s e ∧ eligible (fullStep s e) es

theorem serial_eq (s : Snapshot Global Key Local) (events : List Event)
    (ok : eligible plan update fullStep s events) :
    reference plan update s events = events.foldl fullStep s := by
  induction events generalizing s with
  | nil => rfl
  | cons e es ih =>
    rw [eligible] at ok
    simp only [reference, List.foldl_cons, ← ok.1]
    exact ih _ ok.2

def checked (accept : Bool) (s : Snapshot Global Key Local) (events : List Event) :=
  let fallback := fun _ : Unit => output order (events.foldl fullStep s)
  if accept then
    match fast plan update route started order s events with
    | some result => result
    | none => fallback ()
  else fallback ()

theorem checked_eq_reference (accept : Bool) (s : Snapshot Global Key Local)
    (events : List Event)
    (valid : accept = true → eligible plan update fullStep s events) :
    checked plan update route started order fullStep accept s events =
      output order (events.foldl fullStep s) := by
  cases accept with
  | false => rfl
  | true => simp [checked, fast_eq_reference, serial_eq plan update fullStep s events (valid rfl)]

-- Scatter once instead of filtering the event array for each task.
abbrev Buckets (n : Nat) (Key Change : Type) := Fin n → Array (Edit Key Change)

def enqueue (b : Buckets n Key Change) (e : Edit Key Change) : Buckets n Key Change :=
  fun i => if route e.key = i then (b i).push e else b i

omit [DecidableEq Key] in
theorem scatter_append (xs : List (Edit Key Change)) (b : Buckets n Key Change) (i : Fin n) :
    (xs.foldl (enqueue route) b i).toList = (b i).toList ++ editsFor route i xs := by
  induction xs generalizing b with
  | nil => simp [editsFor]
  | cons e xs ih =>
    rw [List.foldl_cons, ih]
    by_cases h : route e.key = i <;> simp [editsFor, assigned, enqueue, h]

def scatter (xs : List (Edit Key Change)) : Buckets n Key Change :=
  xs.foldl (enqueue route) fun _ => #[]

omit [DecidableEq Key] in
theorem scatter_eq (xs : List (Edit Key Change)) (i : Fin n) :
    (scatter route xs i).toList = editsFor route i xs := by
  simp [scatter, scatter_append]

namespace Completion

variable {Result : Type} (work : Fin n → Result)

def publish (slots : Fin n → Option Result) (i : Fin n) :=
  fun j => if i = j then some (work i) else slots j

def resolve (slots : Fin n → Option Result) :=
  fun i => (slots i).getD (work i)

theorem publish_eq (slots : Fin n → Option Result) (i : Fin n)
    (valid : resolve work slots = work) :
    resolve work (publish work slots i) = work := by
  funext j
  by_cases h : i = j
  · subst i
    simp [resolve, publish]
  · simpa [resolve, publish, h] using congrFun valid j

theorem collect_eq (completed : List (Fin n)) (slots : Fin n → Option Result)
    (valid : resolve work slots = work) :
    resolve work (completed.foldl (publish work) slots) = work := by
  induction completed generalizing slots with
  | nil => exact valid
  | cons i rest ih => exact ih _ (publish_eq work slots i valid)

def scheduled (completed : List (Fin n)) (order : List Key) (s : Store Key Local)
    (xs : List (Edit Key Change)) :=
  let compute := lane update route order s xs
  gather route order (resolve compute (completed.foldl (publish compute) (fun _ => none)))

theorem scheduled_eq (completed : List (Fin n)) (order : List Key) (s : Store Key Local)
    (xs : List (Edit Key Change)) :
    scheduled update route completed order s xs =
      parallel update route started order s xs := by
  simp only [scheduled, parallel, finish_submit]
  rw [collect_eq _ _ _ (by rfl)]

end Completion

-- Worker steps use the table at the end of the scan. Reading the same
-- slot immediately would produce the actor label of the serial step.
namespace Owners

variable {Owner : Type}
variable (draft : Global → Event → Global × Option (Edit Key (Nat × Change)))
variable (owner : Global → Nat → Option Owner)
variable (stable : ∀ g e i a, owner g i = some a → owner (draft g e).1 i = some a)
variable (found : ∀ g e row, (draft g e).2 = some row →
  ∃ a, owner (draft g e).1 row.change.1 = some a)

def resolve (g : Global) (e : Edit Key (Nat × Change)) : Edit Key (Option Owner × Change) :=
  ⟨e.key, owner g e.change.1, e.change.2⟩

def immediate (g : Global) (e : Event) :=
  let (next, row) := draft g e
  (next, row.map (resolve owner next))

omit [DecidableEq Key] in
include stable in
theorem holds (g : Global) (es : List Event) (i : Nat) (a : Owner)
    (ok : owner g i = some a) : owner (scan draft g es).1 i = some a := by
  induction es generalizing g with
  | nil => exact ok
  | cons e es ih =>
    change owner (scan draft (draft g e).1 es).1 i = some a
    exact ih _ (stable g e i a ok)

omit [DecidableEq Key] in
include stable found in
theorem delayed (g : Global) (es : List Event) :
    scan (immediate draft owner) g es =
      let (last, rows) := scan draft g es
      (last, rows.map (resolve owner last)) := by
  induction es generalizing g with
  | nil => rfl
  | cons e es ih =>
    rcases eq : draft g e with ⟨next, row⟩
    cases row with
    | none => simp [scan, immediate, eq, ih]
    | some row =>
      obtain ⟨a, ha⟩ := found g e row (by rw [eq])
      rw [eq] at ha
      change owner next row.change.1 = some a at ha
      have later := holds draft owner stable next es row.change.1 a ha
      simp [scan, immediate, eq, ih, resolve, ha, later]

variable (apply : Option Owner × Change → Local → Local)

def schedule (g : Global) (xs : List (Edit Key (Nat × Change))) (s : Store Key Local) :=
  let groups := scatter route xs
  let work := fun i =>
    let edits := (groups i).toList.map (resolve owner g)
    queues route (order g) (edits.foldl (write apply) s) i
  let jobs := Vector.ofFn (submit started work)
  gather route (order g) (finish work jobs)

omit [DecidableEq Key] in
theorem resolved_group (g : Global) (xs : List (Edit Key (Nat × Change))) (i : Fin n) :
    (scatter route xs i).toList.map (resolve owner g) =
      editsFor route i (xs.map (resolve owner g)) := by
  rw [scatter_eq]
  simp [editsFor, List.filter_map, Function.comp_def, resolve]

theorem schedule_eq (g : Global) (xs : List (Edit Key (Nat × Change))) (s : Store Key Local) :
    schedule route started order owner apply g xs s =
      parallel apply route started (order g) s (xs.map (resolve owner g)) := by
  simp only [schedule, resolved_group, parallel]
  rfl

def run (s : Snapshot Global Key Local) (es : List Event) := do
  let (last, xs) := scan draft s.1 es
  let issues ← schedule route started order owner apply last xs s.2
  return (last, issues)

include stable found in
theorem run_eq_reference (s : Snapshot Global Key Local) (es : List Event) :
    run route started order draft owner apply s es =
      some (output order (reference (immediate draft owner) apply s es)) := by
  rw [← fast_eq_reference (immediate draft owner) apply route started]
  simp only [run, fast, delayed draft owner stable found, schedule_eq]

def verified (accept : Bool) (s : Snapshot Global Key Local) (es : List Event) :=
  let fallback := fun _ : Unit => output order (es.foldl fullStep s)
  if accept then
    match run route started order draft owner apply s es with
    | some result => result
    | none => fallback ()
  else fallback ()

include stable found in
theorem verified_eq_reference (accept : Bool) (s : Snapshot Global Key Local) (es : List Event)
    (valid : accept = true → eligible (immediate draft owner) apply fullStep s es) :
    verified route started order fullStep draft owner apply accept s es =
      output order (es.foldl fullStep s) := by
  rw [← checked_eq_reference (immediate draft owner) apply route started order fullStep accept s es valid]
  simp only [verified, checked,
    run_eq_reference route started order draft owner stable found apply, fast_eq_reference]

end Owners

-- Reserve names in the shared scan. A worker receives the assigned names
-- for its creations in a second queue, with each issue identity checked.
namespace Reservations

variable {Name Owner : Type}

abbrev Planned (Key Name Change : Type) := Edit Key (Nat × Option Name × Change)

structure Request (Key Change : Type) where
  key : Key
  slot : Nat
  needsName : Bool
  change : Change

def request (e : Planned Key Name Change) : Request Key Change :=
  ⟨e.key, e.change.1, e.change.2.1.isSome, e.change.2.2⟩

def names (xs : List (Planned Key Name Change)) :=
  xs.filterMap fun e => e.change.2.1.map fun name => (e.key, name)

def supply : List (Request Key Change) → List (Key × Name) → Option (List (Planned Key Name Change))
  | [], [] => some []
  | [], _ :: _ => none
  | ⟨k, a, false, c⟩ :: rest, pending =>
    (supply rest pending).map (⟨k, a, none, c⟩ :: ·)
  | ⟨_, _, true, _⟩ :: _, [] => none
  | ⟨k, a, true, c⟩ :: rest, (issued, name) :: pending =>
    if k = issued then (supply rest pending).map (⟨k, a, some name, c⟩ :: ·)
    else none

theorem supply_names (xs : List (Planned Key Name Change)) :
    supply (xs.map request) (names xs) = some xs := by
  induction xs with
  | nil => rfl
  | cons e xs ih =>
    obtain ⟨k, a, key, c⟩ := e
    cases key <;> simp [names, request, supply] at ih ⊢ <;> exact ih

omit [DecidableEq Key] in
theorem routed_names (xs : List (Planned Key Name Change)) (i : Fin n) :
    (names xs).filter (fun pair => assigned route i pair.1) = names (editsFor route i xs) := by
  induction xs with
  | nil => rfl
  | cons e xs ih =>
    obtain ⟨k, a, key, c⟩ := e
    cases test : assigned route i k <;> cases key <;> simp [names, editsFor, test] at ih ⊢ <;> exact ih

def delivered (xs : List (Planned Key Name Change)) (i : Fin n) :=
  supply ((scatter route xs i).toList.map request)
    ((names xs).filter fun pair => assigned route i pair.1)

theorem delivered_eq (xs : List (Planned Key Name Change)) (i : Fin n) :
    delivered route xs i = some (scatter route xs i).toList := by
  rw [delivered, scatter_eq, routed_names, supply_names]

variable (owner : Global → Nat → Option Owner)
variable (apply : Option Owner × Option Name × Change → Local → Local)

def schedule (g : Global) (xs : List (Planned Key Name Change)) (s : Store Key Local) :=
  let work := fun i =>
    let edits := (delivered route xs i).getD [] |>.map (Owners.resolve owner g)
    queues route (order g) (edits.foldl (write apply) s) i
  let jobs := Vector.ofFn (submit started work)
  gather route (order g) (finish work jobs)

theorem schedule_eq (g : Global) (xs : List (Planned Key Name Change)) (s : Store Key Local) :
    schedule route started order owner apply g xs s =
      Owners.schedule route started order owner apply g xs s := by
  simp only [schedule, delivered_eq, Option.getD_some, Owners.schedule]

variable (draft : Global → Event → Global × Option (Planned Key Name Change))
variable (stable : ∀ g e i a, owner g i = some a → owner (draft g e).1 i = some a)
variable (found : ∀ g e row, (draft g e).2 = some row →
  ∃ a, owner (draft g e).1 row.change.1 = some a)

def run (s : Snapshot Global Key Local) (es : List Event) := do
  let (last, xs) := scan draft s.1 es
  let issues ← schedule route started order owner apply last xs s.2
  return (last, issues)

include stable found in
theorem run_eq_reference (s : Snapshot Global Key Local) (es : List Event) :
    run route started order owner apply draft s es =
      some (output order (reference (Owners.immediate draft owner) apply s es)) := by
  rw [← Owners.run_eq_reference route started order draft owner stable found apply]
  simp only [run, Owners.run, schedule_eq]

def verified (accept : Bool) (s : Snapshot Global Key Local) (es : List Event) :=
  let fallback := fun _ : Unit => output order (es.foldl fullStep s)
  if accept then
    match run route started order owner apply draft s es with
    | some result => result
    | none => fallback ()
  else fallback ()

include stable found in
theorem verified_eq_reference (accept : Bool) (s : Snapshot Global Key Local) (es : List Event)
    (valid : accept = true → eligible (Owners.immediate draft owner) apply fullStep s es) :
    verified route started order fullStep owner apply draft accept s es =
      output order (es.foldl fullStep s) := by
  rw [← Owners.verified_eq_reference route started order fullStep draft owner stable found apply accept s es valid]
  simp only [verified, Owners.verified,
    run_eq_reference route started order owner apply draft stable found,
    Owners.run_eq_reference route started order draft owner stable found apply]

end Reservations

def lanes (spare events : Nat) := min (min (spare + 1) (events / 5120)) 8

theorem bounded (spare events : Nat) :
    lanes spare events ≤ spare + 1 ∧ lanes spare events ≤ 8 ∧
    5120 * lanes spare events ≤ events := by
  unfold lanes
  omega

theorem activates (spare events : Nat) :
    2 ≤ lanes spare events ↔ 0 < spare ∧ 2 * 5120 ≤ events := by
  unfold lanes
  omega

end Issued
