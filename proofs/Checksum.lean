import Std

namespace Checksum

-- The two passes have independent prefix bytes and see the same payload.
-- No property of the hash function is needed.
abbrev Pass (Input : Type) := UInt8 → Input → BitVec 64

def le64 (n : BitVec 64) : List (BitVec 8) :=
  (List.range 8).map (fun i => n.extractLsb' (i * 8) 8)

def le128 (n : BitVec 128) : List (BitVec 8) :=
  (List.range 16).map (fun i => n.extractLsb' (i * 8) 8)

def pack (low high : BitVec 64) := low.zeroExtend 128 ||| (high.zeroExtend 128 <<< 64)

theorem pack_eq (low high : BitVec 64) :
    le128 (pack low high) = le64 low ++ le64 high := by
  have join : pack low high = high ++ low := by
    rw [BitVec.append_def, pack, BitVec.or_comm, BitVec.shiftLeftZeroExtend_eq, BitVec.setWidth'_eq]
  rw [join]
  simp [le128, le64, List.range_succ]
  repeat' apply And.intro
  all_goals rw [BitVec.extractLsb'_append_eq_ite (xhi := high) (xlo := low)] <;> simp

variable {Input : Type} (hash : Pass Input)

def reference (bytes : Input) := le64 (hash 0 bytes) ++ le64 (hash 1 bytes)

-- A failed start or join leaves the first pass to the caller.
def start (bytes : Input) (finished : Bool) :=
  if finished then some (Task.spawn fun _ => hash 0 bytes) else none

def fast (bytes : Input) (finished : Bool) :=
  let work := start hash bytes finished
  let high := hash 1 bytes
  let low := match work with
    | some job => job.get
    | none => hash 0 bytes
  le128 (pack low high)

theorem fast_eq_reference (bytes : Input) (finished : Bool) :
    fast hash bytes finished = reference hash bytes := by
  unfold fast reference
  rw [pack_eq]
  cases finished <;> rfl

theorem check_eq (bytes : Input) (expected : List (BitVec 8)) (finished : Bool) :
    (fast hash bytes finished == expected) = (reference hash bytes == expected) := by
  rw [fast_eq_reference]

end Checksum
