import Std

namespace Stamp

def digit (i : Nat) := '0'.toNat + i

-- Emit at least width digits, with leading zeroes.
def padded : Nat → Nat → List Nat
  | 0, n => if n = 0 then [] else (Nat.toDigits 10 n).map Char.toNat
  | width + 1, n => padded width (n / 10) ++ [digit (n % 10)]

def pair (n : Nat) := [digit (n / 10), digit (n % 10)]

theorem pair_eq (n : Nat) (h : n < 100) : pair n = padded 2 n := by
  simp [pair, padded, show n / 10 / 10 = 0 by omega, show n / 10 % 10 = n / 10 by omega]

theorem three (n : Nat) (h : n < 1000) :
    digit (n / 100) :: pair (n % 100) = padded 3 n := by
  rw [padded, ← pair_eq _ (by omega)]
  simp [pair, digit] <;> omega

theorem four (n : Nat) (h : n < 10000) :
    pair (n / 100) ++ pair (n % 100) = padded 4 n := by
  rw [padded, padded, ← pair_eq _ (by omega)]
  simp [pair, digit] <;> omega

structure Date where
  year : Nat
  month : Nat
  day : Nat

def civil (days : Nat) : Date :=
  let z := days + 719468
  let era := z / 146097
  let doe := z % 146097
  let yoe := (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365
  let doy := doe - (365 * yoe + yoe / 4 - yoe / 100)
  let mp := (5 * doy + 2) / 153
  let day := doy - (153 * mp + 2) / 5 + 1
  let month := if mp < 10 then mp + 3 else mp - 9
  ⟨yoe + era * 400 + (if month ≤ 2 then 1 else 0), month, day⟩

theorem date_bounds (days : Nat) (cap : days ≤ 47482) :
    (civil days).year < 10000 ∧ (civil days).month < 100 ∧ (civil days).day < 100 := by
  dsimp only [civil]
  split <;> split <;> omega

def render (year month day hour minute second fraction : List Nat) :=
  year ++ ['-'.toNat] ++ month ++ ['-'.toNat] ++ day ++ ['T'.toNat] ++
    hour ++ [':'.toNat] ++ minute ++ [':'.toNat] ++ second ++ ['.'.toNat] ++
    fraction ++ ['Z'.toNat]

def reference (input : Nat) :=
  let ms := min input 4102444800000
  let date := civil (ms / 1000 / 86400)
  let rest := ms / 1000 % 86400
  render (padded 4 date.year) (padded 2 date.month) (padded 2 date.day)
    (padded 2 (rest / 3600)) (padded 2 (rest % 3600 / 60)) (padded 2 (rest % 60))
    (padded 3 (ms % 1000))

def fast (input : Nat) :=
  let ms := min input 4102444800000
  let date := civil (ms / 1000 / 86400)
  let rest := ms / 1000 % 86400
  let fraction := ms % 1000
  render (pair (date.year / 100) ++ pair (date.year % 100)) (pair date.month) (pair date.day)
    (pair (rest / 3600)) (pair (rest % 3600 / 60)) (pair (rest % 60))
    (digit (fraction / 100) :: pair (fraction % 100))

theorem fast_eq_reference (input : Nat) : fast input = reference input := by
  let ms := min input 4102444800000
  have cap : ms ≤ 4102444800000 := Nat.min_le_right ..
  obtain ⟨year, month, day⟩ := date_bounds (ms / 1000 / 86400) (by omega)
  unfold fast reference
  dsimp only
  rw [four _ year, pair_eq _ month, pair_eq _ day, pair_eq _ (by omega),
    pair_eq _ (by omega), pair_eq _ (by omega), three _ (by omega)]

end Stamp
