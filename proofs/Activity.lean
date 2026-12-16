import Std

namespace Activity

abbrev Key := Nat
abbrev Id := Nat
abbrev Table := Array (Key × Id)

namespace Table

def keys (t : Table) := t.toList.map Prod.fst

def change (merge : Id → Id → Id) (t : Table) (i : Nat) (id : Id) : Table :=
  t.modify i fun (k, old) => (k, merge old id)

def write (merge : Id → Id → Id) (t : Table) (key : Key) (id : Id) : Table :=
  if key ∈ keys t then change merge t ((keys t).idxOf key) id else t.push (key, id)

-- A slot records the first insertion position of its key.
def Holds (t : Table) (key : Key) (i : Nat) : Prop :=
  key ∈ keys t ∧ (keys t).idxOf key = i

theorem keys_change (merge : Id → Id → Id) (t : Table) (i : Nat) (id : Id) :
    keys (change merge t i id) = keys t := by
  simp only [keys, change, Array.toList_modify]
  generalize t.toList = xs
  induction xs generalizing i with
  | nil => simp
  | cons x xs ih =>
    cases i <;> simp [ih]

theorem keys_push (t : Table) (k : Key) (id : Id) :
    keys (t.push (k, id)) = keys t ++ [k] := by simp [keys]

theorem stored (merge : Id → Id → Id) (t : Table) (k : Key) (id : Id) :
    Holds (write merge t k id) k ((keys t).idxOf k) := by
  by_cases h : k ∈ keys t
  · simp [Holds, write, h, keys_change]
  · simp [Holds, write, h, keys_push, List.idxOf_append, List.idxOf_eq_length h]

theorem stable {t : Table} {k : Key} {i : Nat} (h : Holds t k i)
    (merge : Id → Id → Id) (other : Key) (id : Id) :
    Holds (write merge t other id) k i := by
  unfold write
  split
  · simp [Holds, keys_change, h.1, h.2]
  · simp [Holds, keys_push, List.idxOf_append, h.1, h.2]

theorem shortcut {t : Table} {k : Key} {i : Nat} (h : Holds t k i)
    (merge : Id → Id → Id) (id : Id) :
    change merge t i id = write merge t k id := by
  simp [write, h.1, h.2]

end Table

-- Equal source tokens stand for the same replica and immutable actor. Different
-- tokens may still yield the same thread, the same owner label, or both.
structure Actor where
  thread : Key
  owner : Key

structure Event where
  source : Nat
  bucket : Nat
  id : Id

structure State where
  threads : Table
  owners : Table
  label : Key

def latest (_ new : Id) := new

def record (decode : Nat → Actor) (s : State) (e : Event) : State :=
  let a := decode e.source
  ⟨Table.write latest s.threads a.thread e.id,
   Table.write max s.owners a.owner e.id,
   a.owner⟩

def reference (decode : Nat → Actor) (s : State) (events : List Event) : State :=
  events.foldl (record decode) s

structure Slot where
  source : Nat
  threadAt : Nat
  ownerAt : Nat
  label : Key

def locate (decode : Nat → Actor) (s : State) (src : Nat) : Slot :=
  let a := decode src
  ⟨src, (Table.keys s.threads).idxOf a.thread, (Table.keys s.owners).idxOf a.owner, a.owner⟩

def Valid (decode : Nat → Actor) (s : State) (slot : Slot) : Prop :=
  let a := decode slot.source
  Table.Holds s.threads a.thread slot.threadAt ∧
  Table.Holds s.owners a.owner slot.ownerAt ∧ a.owner = slot.label

theorem inserted (d : Nat → Actor) (s : State) (e : Event) :
    Valid d (record d s e) (locate d s e.source) :=
  ⟨Table.stored .., Table.stored .., rfl⟩

theorem preserved {d : Nat → Actor} {s : State} {slot : Slot}
    (h : Valid d s slot) (e : Event) : Valid d (record d s e) slot :=
  ⟨Table.stable h.1 .., Table.stable h.2.1 .., h.2.2⟩

def reuse (s : State) (slot : Slot) (id : Id) : State :=
  ⟨Table.change latest s.threads slot.threadAt id,
   Table.change max s.owners slot.ownerAt id,
   slot.label⟩

theorem hit {d : Nat → Actor} {s : State} {slot : Slot} {e : Event}
    (h : Valid d s slot) (same : slot.source = e.source) :
    reuse s slot e.id = record d s e := by
  unfold reuse record
  rw [← same, Table.shortcut h.1, Table.shortcut h.2.1, ← h.2.2]

structure Batch where
  state : State
  cache : Array (Option Slot)

def Sound (d : Nat → Actor) (b : Batch) : Prop :=
  ∀ (i : Nat) slot, b.cache[i]?.join = some slot → Valid d b.state slot

def miss (d : Nat → Actor) (b : Batch) (e : Event) : Batch :=
  ⟨record d b.state e,
   b.cache.modify e.bucket fun _ => some (locate d b.state e.source)⟩

def step (d : Nat → Actor) (b : Batch) (e : Event) : Batch :=
  match b.cache[e.bucket]?.join with
  | some slot =>
    if slot.source = e.source then ⟨reuse b.state slot e.id, b.cache⟩ else miss d b e
  | none => miss d b e

theorem miss_sound {d : Nat → Actor} {b : Batch} (h : Sound d b) (e : Event) :
    Sound d (miss d b e) := by
  intro i slot seen
  simp only [miss, Array.getElem?_modify] at seen
  split at seen
  · cases hrow : b.cache[i]? <;> simp [hrow] at seen
    subst slot
    exact inserted d b.state e
  · exact preserved (h i slot seen) e

theorem step_eq {d : Nat → Actor} {b : Batch} (h : Sound d b) (e : Event) :
    (step d b e).state = record d b.state e ∧ Sound d (step d b e) := by
  unfold step
  cases seen : b.cache[e.bucket]?.join with
  | none => exact ⟨rfl, miss_sound h e⟩
  | some slot =>
    by_cases same : slot.source = e.source
    · simp only [ite_eq_left same, hit (h _ _ seen) same]
      exact ⟨True.intro, fun i s valid => preserved (h i s valid) e⟩
    · simp only [ite_eq_right same]
      exact ⟨rfl, miss_sound h e⟩

theorem fold_eq {d : Nat → Actor} {b : Batch} (h : Sound d b) (events : List Event) :
    (events.foldl (step d) b).state = reference d b.state events := by
  induction events generalizing b with
  | nil => rfl
  | cons e events ih =>
    obtain ⟨same, sound⟩ := step_eq h e
    calc
      _ = reference d (step d b e).state events := ih sound
      _ = reference d (record d b.state e) events := by rw [same]
      _ = _ := rfl

def fast (d : Nat → Actor) (s : State) (events : List Event) (capacity : Nat) : State :=
  (events.foldl (step d) ⟨s, Array.replicate capacity none⟩).state

theorem fast_eq_reference (d : Nat → Actor) (s : State) (events : List Event) (capacity : Nat) :
    fast d s events capacity = reference d s events := by
  apply fold_eq
  intro i slot found
  simp only [Array.getElem?_replicate] at found
  split at found <;> contradiction

end Activity
