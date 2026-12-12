/-
  Formal Invariant Proofs for Loro Compact Collections (`crates/loro-common`)

  Target toolchain: Lean 4 (leanprover/lean4:v4.33.1), zero external dependencies,
  zero `sorry`, zero custom axioms (pure standard `[propext, Classical.choice, Quot.sound]` at most).
  Verify with:
    /Users/zxch3n/.elan/toolchains/leanprover--lean4---v4.33.1/bin/lean \
      crates/loro-common/proofs/CompactCollections.lean
-/

namespace CompactCollections

-- ============================================================================
-- Section 1: RawMap / RawCtrl Invariants (`compact_map.rs`)
-- ============================================================================

namespace CompactMap

def EMPTY : UInt8 := 0x00
def DELETED : UInt8 := 0x01
def MIN_CAP : Nat := 4

def isOccupied (c : UInt8) : Bool :=
  c ≥ 0x80

def h2_64 (hash : UInt64) : UInt8 :=
  (hash >>> 57).toUInt8 ||| 0x80

def h2_32 (hash : UInt64) : UInt8 :=
  ((hash >>> 25) ^^^ (hash >>> 57)).toUInt8 ||| 0x80

theorem isOccupied_iff_ge_128 (c : UInt8) :
    isOccupied c = true ↔ c.toNat ≥ 128 := by
  unfold isOccupied
  change (decide (c.toNat ≥ 128) = true) ↔ c.toNat ≥ 128
  simp

private theorem lor_128_ge_128 (n : Nat) : n ||| 128 ≥ 128 := by
  have hbit : (n ||| 128).testBit 7 = true := by
    rw [Nat.testBit_or]
    have h7 : Nat.testBit 128 7 = true := by decide
    simp [h7]
  rw [Nat.testBit_eq_decide_div_mod_eq] at hbit
  have hdiv : ((n ||| 128) / 2 ^ 7) % 2 = 1 := by simpa using hbit
  have hpos : (n ||| 128) / 128 ≥ 1 := by
    cases hz : (n ||| 128) / 128 with
    | zero =>
        have : (2 ^ 7) = 128 := by decide
        rw [this, hz] at hdiv
        simp at hdiv
    | succ k => omega
  omega

private theorem uint8_or_0x80_ge_128 (b : UInt8) : (b ||| 0x80).toNat ≥ 128 := by
  change (b.toNat ||| (0x80 : UInt8).toNat) ≥ 128
  have : (0x80 : UInt8).toNat = 128 := by decide
  rw [this]
  exact lor_128_ge_128 b.toNat

theorem h2_64_ge_128 (hash : UInt64) :
    (h2_64 hash).toNat ≥ 128 ∧ isOccupied (h2_64 hash) = true := by
  have hnat : (h2_64 hash).toNat ≥ 128 := by
    unfold h2_64
    exact uint8_or_0x80_ge_128 _
  exact ⟨hnat, (isOccupied_iff_ge_128 _).mpr hnat⟩

theorem h2_32_ge_128 (hash : UInt64) :
    (h2_32 hash).toNat ≥ 128 ∧ isOccupied (h2_32 hash) = true := by
  have hnat : (h2_32 hash).toNat ≥ 128 := by
    unfold h2_32
    exact uint8_or_0x80_ge_128 _
  exact ⟨hnat, (isOccupied_iff_ge_128 _).mpr hnat⟩

theorem h2_64_ne_empty_deleted (hash : UInt64) :
    h2_64 hash ≠ EMPTY ∧ h2_64 hash ≠ DELETED := by
  have h := (h2_64_ge_128 hash).1
  constructor <;> intro heq <;> rw [heq] at h <;> revert h <;> decide

theorem h2_32_ne_empty_deleted (hash : UInt64) :
    h2_32 hash ≠ EMPTY ∧ h2_32 hash ≠ DELETED := by
  have h := (h2_32_ge_128 hash).1
  constructor <;> intro heq <;> rw [heq] at h <;> revert h <;> decide

theorem empty_not_occupied : isOccupied EMPTY = false := by
  decide

theorem deleted_not_occupied : isOccupied DELETED = false := by
  decide

theorem empty_ne_deleted : EMPTY ≠ DELETED := by
  decide

def IsPowerOfTwo (n : Nat) : Prop := ∃ k : Nat, n = 2 ^ k

theorem pow2_pos {n : Nat} (h : IsPowerOfTwo n) : n ≥ 1 := by
  rcases h with ⟨k, rfl⟩
  exact Nat.one_le_pow k 2 (by decide)

theorem pow2_ge_min_cases {cap : Nat} (hp : IsPowerOfTwo cap) (hge : cap ≥ MIN_CAP) :
    cap = MIN_CAP ∨ cap ≥ 8 := by
  rcases hp with ⟨k, rfl⟩
  cases Nat.lt_or_ge k 3 with
  | inr hk3 =>
      right
      calc 8 = 2 ^ 3 := by decide
      _ ≤ 2 ^ k := Nat.pow_le_pow_right (by decide) hk3
  | inl hk3 =>
      left
      unfold MIN_CAP at hge ⊢
      have hk2 : k = 2 := by
        cases k with
        | zero => simp at hge
        | succ k1 =>
            cases k1 with
            | zero => simp at hge
            | succ k2 =>
                cases k2 with
                | zero => rfl
                | succ k3 => omega
      subst hk2
      decide

def maxLoad (cap : Nat) : Nat :=
  if cap = 0 then 0
  else if cap ≤ MIN_CAP then cap - 1
  else cap - cap / 8

theorem maxLoad_pos_and_lt_cap (cap : Nat) (h : cap ≥ MIN_CAP) (hp : IsPowerOfTwo cap) :
    0 < maxLoad cap ∧ maxLoad cap < cap := by
  rcases pow2_ge_min_cases hp h with rfl | hge8
  · simp [maxLoad, MIN_CAP]
  · unfold maxLoad MIN_CAP at *
    by_cases h0 : cap = 0 <;> by_cases h4 : cap ≤ 4
    · simp [h0]; omega
    · simp [h0]; omega
    · simp [h0, h4]; omega
    · simp [h0, h4]; omega

theorem cap_sub_maxLoad_ge_one (cap : Nat) (h : cap ≥ MIN_CAP) (hp : IsPowerOfTwo cap) :
    cap - maxLoad cap ≥ 1 := by
  have hlt := (maxLoad_pos_and_lt_cap cap h hp).2
  omega

def nextPow2Aux (n p : Nat) : Nat :=
  if _h : p = 0 ∨ p ≥ n then p
  else nextPow2Aux n (p * 2)
termination_by n - p
decreasing_by
  omega

def nextPow2 (n : Nat) : Nat :=
  nextPow2Aux n 1

theorem nextPow2Aux_ge {n p : Nat} (hp : p ≥ 1) :
    nextPow2Aux n p ≥ n := by
  unfold nextPow2Aux
  split
  · rename_i h
    rcases h with rfl | hge
    · contradiction
    · exact hge
  · exact nextPow2Aux_ge (by omega)
termination_by n - p
decreasing_by
  omega

theorem nextPow2Aux_pow2 {n p : Nat} (hp : IsPowerOfTwo p) :
    IsPowerOfTwo (nextPow2Aux n p) := by
  unfold nextPow2Aux
  split
  · exact hp
  · rcases hp with ⟨k, rfl⟩
    apply nextPow2Aux_pow2 ⟨k + 1, ?_⟩
    rw [Nat.pow_succ]
termination_by n - p
decreasing_by
  omega

theorem nextPow2Aux_le_pow2 {n p m : Nat} (hp : IsPowerOfTwo p) (hm : IsPowerOfTwo m)
    (hle : p ≤ m) (hn : n ≤ m) :
    nextPow2Aux n p ≤ m := by
  unfold nextPow2Aux
  split
  · exact hle
  · rename_i hnot
    have hp1 : p ≥ 1 := pow2_pos hp
    have hlt : p < n := by omega
    have hpm : p < m := Nat.lt_of_lt_of_le hlt hn
    rcases hp with ⟨k, rfl⟩
    rcases hm with ⟨j, rfl⟩
    have hkj : k < j := by
      cases Nat.lt_or_ge k j with
      | inl hlt_kj => exact hlt_kj
      | inr hge_kj =>
          have hpow : 2 ^ j ≤ 2 ^ k := Nat.pow_le_pow_right (by decide) hge_kj
          omega
    have hmul : 2 ^ k * 2 ≤ 2 ^ j := by
      rw [← Nat.pow_succ]
      exact Nat.pow_le_pow_right (by decide) hkj
    exact nextPow2Aux_le_pow2 ⟨k + 1, by rw [Nat.pow_succ]⟩ ⟨j, rfl⟩ hmul hn
termination_by n - p
decreasing_by
  omega

theorem nextPow2_ge (n : Nat) : nextPow2 n ≥ n :=
  nextPow2Aux_ge (by decide)

theorem nextPow2_pow2 (n : Nat) : IsPowerOfTwo (nextPow2 n) :=
  nextPow2Aux_pow2 ⟨0, by decide⟩

theorem nextPow2_le_of_pow2 {n m : Nat} (hm : IsPowerOfTwo m) (hn : n ≤ m) :
    nextPow2 n ≤ m :=
  nextPow2Aux_le_pow2 ⟨0, by decide⟩ hm (pow2_pos hm) hn

/-- Exact mirror of Rust `cap_for_len(len)` with `div_ceil(len, 7) = (len + 6) / 7`. -/
def capForLen (len : Nat) : Nat :=
  if len = 0 then 0
  else if len < MIN_CAP then MIN_CAP
  else nextPow2 (len + (len + 6) / 7)

theorem capForLen_bounds_general (len k : Nat) (hk : k ≥ 2) (hlen0 : 0 < len)
    (hlenMax : len ≤ maxLoad (2 ^ k)) :
    let cap := capForLen len
    MIN_CAP ≤ cap ∧
    IsPowerOfTwo cap ∧
    len ≤ maxLoad cap ∧
    cap ≤ 2 ^ k ∧
    len + (len + 6) / 7 ≤ 2 ^ k := by
  have hk4 : 4 ≤ 2 ^ k := by
    calc 4 = 2 ^ 2 := by decide
    _ ≤ 2 ^ k := Nat.pow_le_pow_right (by decide) hk
  by_cases hlt : len < MIN_CAP
  · have hcap : capForLen len = MIN_CAP := by
      simp [capForLen, Nat.ne_of_gt hlen0, hlt]
    rw [hcap]
    have hml4 : maxLoad MIN_CAP = 3 := by decide
    have hceil : (len + 6) / 7 ≤ 1 := by simp [MIN_CAP] at hlt; omega
    refine ⟨by omega, ⟨2, by decide⟩, ?_, hk4, ?_⟩
    · rw [hml4]; simp [MIN_CAP] at hlt; omega
    · simp [MIN_CAP] at hlt; omega
  · have hge4 : len ≥ 4 := by simp [MIN_CAP] at hlt; omega
    have hmin_ge5 : len + (len + 6) / 7 ≥ 5 := by omega
    have hcap_eq : capForLen len = nextPow2 (len + (len + 6) / 7) := by
      simp [capForLen, Nat.ne_of_gt hlen0, hlt]
    have hpow2 : IsPowerOfTwo (capForLen len) := by
      rw [hcap_eq]; exact nextPow2_pow2 _
    have hge_min : capForLen len ≥ len + (len + 6) / 7 := by
      rw [hcap_eq]; exact nextPow2_ge _
    have hcap_ge5 : capForLen len ≥ 5 := by omega
    have hcap_ge8 : capForLen len ≥ 8 := by
      rcases hpow2 with ⟨e, he⟩
      rw [he] at hcap_ge5 ⊢
      have he3 : e ≥ 3 := by
        cases Nat.lt_or_ge e 3 with
        | inr hge3 => exact hge3
        | inl hlt3 =>
            have he2 : e ≤ 2 := by omega
            have hpow : 2 ^ e ≤ 2 ^ 2 := Nat.pow_le_pow_right (by decide) he2
            omega
      calc 8 = 2 ^ 3 := by decide
      _ ≤ 2 ^ e := Nat.pow_le_pow_right (by decide) he3
    have hno_ovf : len + (len + 6) / 7 ≤ 2 ^ k := by
      by_cases hk2 : k = 2
      · subst hk2
        have hml : maxLoad (2 ^ 2) = 3 := by decide
        omega
      · have hk3 : k ≥ 3 := by omega
        have hk8 : 2 ^ k ≥ 8 := by
          calc 8 = 2 ^ 3 := by decide
          _ ≤ 2 ^ k := Nat.pow_le_pow_right (by decide) hk3
        have hmul8 : 2 ^ k = 8 * 2 ^ (k - 3) := by
          have : k = (k - 3) + 3 := by omega
          rw [this, Nat.pow_add]
          simp [Nat.mul_comm]
        have hmlk : maxLoad (2 ^ k) = 2 ^ k - (2 ^ k) / 8 := by
          unfold maxLoad MIN_CAP
          by_cases hz : 2 ^ k = 0 <;> by_cases hle4 : 2 ^ k ≤ 4 <;> simp [hz, hle4] <;> omega
        omega
    have hcap_le_max : capForLen len ≤ 2 ^ k := by
      rw [hcap_eq]
      exact nextPow2_le_of_pow2 ⟨k, rfl⟩ hno_ovf
    have hml_cap : maxLoad (capForLen len) = capForLen len - (capForLen len) / 8 := by
      unfold maxLoad MIN_CAP
      by_cases hz : capForLen len = 0 <;> by_cases hle4 : capForLen len ≤ 4 <;> simp [hz, hle4] <;> omega
    have hload_ok : len ≤ maxLoad (capForLen len) := by
      rw [hml_cap]
      omega
    refine ⟨by simp [MIN_CAP]; omega, hpow2, hload_ok, hcap_le_max, hno_ovf⟩

theorem capForLen_bounds_32 (len : Nat) (h0 : 0 < len) (hm : len ≤ maxLoad (2 ^ 30)) :
    let cap := capForLen len
    MIN_CAP ≤ cap ∧ IsPowerOfTwo cap ∧ len ≤ maxLoad cap ∧ cap ≤ 2 ^ 30 ∧
      len + (len + 6) / 7 ≤ 2 ^ 30 :=
  capForLen_bounds_general len 30 (by decide) h0 hm

theorem capForLen_bounds_64 (len : Nat) (h0 : 0 < len) (hm : len ≤ maxLoad (2 ^ 62)) :
    let cap := capForLen len
    MIN_CAP ≤ cap ∧ IsPowerOfTwo cap ∧ len ≤ maxLoad cap ∧ cap ≤ 2 ^ 62 ∧
      len + (len + 6) / 7 ≤ 2 ^ 62 :=
  capForLen_bounds_general len 62 (by decide) h0 hm

-- Finite slot counting helpers over `Fin cap`
def countPred {cap : Nat} (p : Fin cap → Bool) : Nat :=
  (List.finRange cap).countP p

def countOccupied {cap : Nat} (ctrl : Fin cap → UInt8) : Nat :=
  countPred (fun i => isOccupied (ctrl i))

def countEmpty {cap : Nat} (ctrl : Fin cap → UInt8) : Nat :=
  countPred (fun i => ctrl i == EMPTY)

def updateFin {α : Type} {cap : Nat} (f : Fin cap → α) (idx : Fin cap) (v : α) : Fin cap → α :=
  fun j => if j = idx then v else f j

theorem countP_update {cap : Nat} (xs : List (Fin cap)) (hnodup : xs.Nodup)
    (idx : Fin cap) (hmem : idx ∈ xs) (p q : Fin cap → Bool)
    (hother : ∀ j, j ≠ idx → q j = p j) :
    xs.countP q + (if p idx then 1 else 0) = xs.countP p + (if q idx then 1 else 0) := by
  induction xs with
  | nil => cases hmem
  | cons a t ih =>
      simp only [List.nodup_cons] at hnodup
      simp only [List.mem_cons] at hmem
      by_cases ha : a = idx
      · subst ha
        have htail : t.countP q = t.countP p := by
          apply List.countP_congr
          intro x hx
          have hne : x ≠ a := fun h => hnodup.1 (h ▸ hx)
          rw [hother x hne]
        simp only [List.countP_cons, htail]
        cases hp : p a <;> cases hq : q a <;> simp <;> omega
      · have hmem_t : idx ∈ t := by
          rcases hmem with rfl | hm
          · contradiction
          · exact hm
        have ih_t := ih hnodup.2 hmem_t
        have hqa : q a = p a := hother a ha
        simp only [List.countP_cons, hqa]
        cases hp : p a <;> simp <;> omega

theorem countPred_update {cap : Nat} (idx : Fin cap) (p q : Fin cap → Bool)
    (hother : ∀ j, j ≠ idx → q j = p j) :
    countPred q + (if p idx then 1 else 0) = countPred p + (if q idx then 1 else 0) :=
  countP_update (List.finRange cap) (List.nodup_finRange cap) idx (List.mem_finRange idx) p q hother

theorem exists_of_countPred_pos {cap : Nat} {p : Fin cap → Bool} (h : countPred p > 0) :
    ∃ i : Fin cap, p i = true := by
  unfold countPred at h
  have ⟨i, _, hi⟩ := List.countP_pos_iff.mp h
  exact ⟨i, hi⟩

theorem countPred_eq_zero {cap : Nat} {p : Fin cap → Bool}
    (h : ∀ i : Fin cap, p i = false) : countPred p = 0 := by
  unfold countPred
  rw [List.countP_eq_zero]
  intro i _
  simp [h i]

theorem countPred_eq_len {cap : Nat} {p : Fin cap → Bool}
    (h : ∀ i : Fin cap, p i = true) : countPred p = cap := by
  unfold countPred
  rw [List.countP_eq_length.mpr (fun i _ => h i), List.length_finRange]

/-- Metadata & slot-initialization state for `RawMap` / `RawCtrl`. -/
structure CtrlState (cap : Nat) where
  ctrl : Fin cap → UInt8
  init : Fin cap → Bool
  len : Nat
  growthLeft : Nat

structure CtrlInv {cap : Nat} (s : CtrlState cap) : Prop where
  cap_ge : cap ≥ MIN_CAP
  cap_pow2 : IsPowerOfTwo cap
  slot_init_bijection : ∀ i : Fin cap, (isOccupied (s.ctrl i) = true) ↔ (s.init i = true)
  ctrl_valid : ∀ i : Fin cap, s.ctrl i = EMPTY ∨ s.ctrl i = DELETED ∨ isOccupied (s.ctrl i) = true
  len_eq : s.len = countOccupied s.ctrl
  empty_eq : countEmpty s.ctrl = (cap - maxLoad cap) + s.growthLeft
  growth_le : s.growthLeft ≤ maxLoad cap

theorem init_alloc_preserves (cap : Nat) (hge : cap ≥ MIN_CAP) (hp : IsPowerOfTwo cap) :
    CtrlInv (cap := cap) {
      ctrl := fun _ => EMPTY
      init := fun _ => false
      len := 0
      growthLeft := maxLoad cap
    } := by
  refine ⟨hge, hp, ?_, ?_, ?_, ?_, Nat.le_refl _⟩
  · intro i; simp [empty_not_occupied]
  · intro i; exact Or.inl rfl
  · symm
    exact countPred_eq_zero (fun _ => empty_not_occupied)
  · have hce : countEmpty (fun _ : Fin cap => EMPTY) = cap :=
      countPred_eq_len (fun _ => beq_self_eq_true EMPTY)
    have hml := (maxLoad_pos_and_lt_cap cap hge hp).2
    dsimp only [countEmpty] at hce ⊢
    omega

theorem commit_insert_empty_preserves {cap : Nat} (s : CtrlState cap) (hs : CtrlInv s)
    (slot : Fin cap) (tag : UInt8) (htag : isOccupied tag = true)
    (hempty : s.ctrl slot = EMPTY) (hgl : s.growthLeft > 0) :
    CtrlInv (cap := cap) {
      ctrl := updateFin s.ctrl slot tag
      init := updateFin s.init slot true
      len := s.len + 1
      growthLeft := s.growthLeft - 1
    } := by
  have htag_ne_empty : tag ≠ EMPTY := by
    intro h; rw [h, empty_not_occupied] at htag; contradiction
  refine ⟨hs.cap_ge, hs.cap_pow2, ?_, ?_, ?_, ?_, ?_⟩
  · intro i
    by_cases hi : i = slot
    · subst hi; simp [updateFin, htag]
    · simp only [updateFin, hi, ↓reduceIte]; exact hs.slot_init_bijection i
  · intro i
    by_cases hi : i = slot
    · subst hi; simp [updateFin, htag]
    · simp only [updateFin, hi, ↓reduceIte]; exact hs.ctrl_valid i
  · have hupd := countPred_update slot
      (fun i => isOccupied (s.ctrl i))
      (fun i => isOccupied (updateFin s.ctrl slot tag i))
      (fun j hj => by simp [updateFin, hj])
    simp only [updateFin, ↓reduceIte, hempty, empty_not_occupied, htag,
      Bool.false_eq_true, Nat.add_zero] at hupd
    change countOccupied (updateFin s.ctrl slot tag) = countOccupied s.ctrl + 1 at hupd
    have hle := hs.len_eq
    dsimp only
    omega
  · have hupd := countPred_update slot
      (fun i => s.ctrl i == EMPTY)
      (fun i => updateFin s.ctrl slot tag i == EMPTY)
      (fun j hj => by simp [updateFin, hj])
    have hbeq : (tag == EMPTY) = false := beq_false_of_ne htag_ne_empty
    simp only [updateFin, ↓reduceIte, hempty, beq_self_eq_true, hbeq,
      Bool.false_eq_true, Nat.add_zero] at hupd
    change countEmpty (updateFin s.ctrl slot tag) + 1 = countEmpty s.ctrl at hupd
    have hee := hs.empty_eq
    dsimp only
    omega
  · have := hs.growth_le
    dsimp only
    omega

theorem commit_insert_deleted_preserves {cap : Nat} (s : CtrlState cap) (hs : CtrlInv s)
    (slot : Fin cap) (tag : UInt8) (htag : isOccupied tag = true)
    (hdel : s.ctrl slot = DELETED) :
    CtrlInv (cap := cap) {
      ctrl := updateFin s.ctrl slot tag
      init := updateFin s.init slot true
      len := s.len + 1
      growthLeft := s.growthLeft
    } := by
  have htag_ne_empty : tag ≠ EMPTY := by
    intro h; rw [h, empty_not_occupied] at htag; contradiction
  have hdel_ne_empty : DELETED ≠ EMPTY := empty_ne_deleted.symm
  refine ⟨hs.cap_ge, hs.cap_pow2, ?_, ?_, ?_, ?_, hs.growth_le⟩
  · intro i
    by_cases hi : i = slot
    · subst hi; simp [updateFin, htag]
    · simp only [updateFin, hi, ↓reduceIte]; exact hs.slot_init_bijection i
  · intro i
    by_cases hi : i = slot
    · subst hi; simp [updateFin, htag]
    · simp only [updateFin, hi, ↓reduceIte]; exact hs.ctrl_valid i
  · have hupd := countPred_update slot
      (fun i => isOccupied (s.ctrl i))
      (fun i => isOccupied (updateFin s.ctrl slot tag i))
      (fun j hj => by simp [updateFin, hj])
    simp only [updateFin, ↓reduceIte, hdel, deleted_not_occupied, htag,
      Bool.false_eq_true, Nat.add_zero] at hupd
    change countOccupied (updateFin s.ctrl slot tag) = countOccupied s.ctrl + 1 at hupd
    have hle := hs.len_eq
    dsimp only
    omega
  · have hupd := countPred_update slot
      (fun i => s.ctrl i == EMPTY)
      (fun i => updateFin s.ctrl slot tag i == EMPTY)
      (fun j hj => by simp [updateFin, hj])
    have hbeq1 : (DELETED == EMPTY) = false := beq_false_of_ne hdel_ne_empty
    have hbeq2 : (tag == EMPTY) = false := beq_false_of_ne htag_ne_empty
    simp only [updateFin, ↓reduceIte, hdel, hbeq1, hbeq2,
      Bool.false_eq_true, Nat.add_zero] at hupd
    change countEmpty (updateFin s.ctrl slot tag) = countEmpty s.ctrl at hupd
    dsimp only
    rw [hupd]
    exact hs.empty_eq

/-- Covers `remove`, `retain`, `drain`, and partial `clear` drop panic! -/
theorem mark_deleted_preserves {cap : Nat} (s : CtrlState cap) (hs : CtrlInv s)
    (slot : Fin cap) (hocc : isOccupied (s.ctrl slot) = true) :
    CtrlInv (cap := cap) {
      ctrl := updateFin s.ctrl slot DELETED
      init := updateFin s.init slot false
      len := s.len - 1
      growthLeft := s.growthLeft
    } := by
  have hocc_ne_empty : s.ctrl slot ≠ EMPTY := by
    intro h; rw [h, empty_not_occupied] at hocc; contradiction
  have hdel_ne_empty : DELETED ≠ EMPTY := empty_ne_deleted.symm
  have hlen_pos : s.len ≥ 1 := by
    rw [hs.len_eq]
    unfold countOccupied countPred
    exact List.countP_pos_iff.mpr ⟨slot, List.mem_finRange slot, hocc⟩
  refine ⟨hs.cap_ge, hs.cap_pow2, ?_, ?_, ?_, ?_, hs.growth_le⟩
  · intro i
    by_cases hi : i = slot
    · subst hi; simp [updateFin, deleted_not_occupied]
    · simp only [updateFin, hi, ↓reduceIte]; exact hs.slot_init_bijection i
  · intro i
    by_cases hi : i = slot
    · subst hi; right; left; simp [updateFin]
    · simp only [updateFin, hi, ↓reduceIte]; exact hs.ctrl_valid i
  · have hupd := countPred_update slot
      (fun i => isOccupied (s.ctrl i))
      (fun i => isOccupied (updateFin s.ctrl slot DELETED i))
      (fun j hj => by simp [updateFin, hj])
    simp only [updateFin, ↓reduceIte, hocc, deleted_not_occupied,
      Bool.false_eq_true, Nat.add_zero] at hupd
    change countOccupied (updateFin s.ctrl slot DELETED) + 1 = countOccupied s.ctrl at hupd
    have hle := hs.len_eq
    dsimp only
    omega
  · have hupd := countPred_update slot
      (fun i => s.ctrl i == EMPTY)
      (fun i => updateFin s.ctrl slot DELETED i == EMPTY)
      (fun j hj => by simp [updateFin, hj])
    have hbeq1 : (s.ctrl slot == EMPTY) = false := beq_false_of_ne hocc_ne_empty
    have hbeq2 : (DELETED == EMPTY) = false := beq_false_of_ne hdel_ne_empty
    simp only [updateFin, ↓reduceIte, hbeq1, hbeq2,
      Bool.false_eq_true, Nat.add_zero] at hupd
    change countEmpty (updateFin s.ctrl slot DELETED) = countEmpty s.ctrl at hupd
    dsimp only
    rw [hupd]
    exact hs.empty_eq

theorem reset_empty_preserves {cap : Nat} (s : CtrlState cap) (hs : CtrlInv s)
    (hlen0 : s.len = 0) :
    CtrlInv (cap := cap) {
      ctrl := fun _ => EMPTY
      init := s.init
      len := 0
      growthLeft := maxLoad cap
    } := by
  have hnone : ∀ i : Fin cap, isOccupied (s.ctrl i) = false := by
    intro i
    by_cases hi : isOccupied (s.ctrl i) = true
    · have hpos : countOccupied s.ctrl > 0 := by
        unfold countOccupied countPred
        exact List.countP_pos_iff.mpr ⟨i, List.mem_finRange i, hi⟩
      have := hs.len_eq
      omega
    · cases h : isOccupied (s.ctrl i)
      · rfl
      · contradiction
  have hinv := init_alloc_preserves cap hs.cap_ge hs.cap_pow2
  refine ⟨hs.cap_ge, hs.cap_pow2, ?_, hinv.ctrl_valid, hinv.len_eq, hinv.empty_eq, hinv.growth_le⟩
  intro i
  rw [empty_not_occupied]
  have hbij := hs.slot_init_bijection i
  rw [hnone i] at hbij
  simpa using hbij

theorem always_has_empty {cap : Nat} {s : CtrlState cap} (hs : CtrlInv s) :
    ∃ i : Fin cap, s.ctrl i = EMPTY := by
  have hsub := cap_sub_maxLoad_ge_one cap hs.cap_ge hs.cap_pow2
  have hpos : countEmpty s.ctrl > 0 := by rw [hs.empty_eq]; omega
  have ⟨i, hi⟩ := exists_of_countPred_pos hpos
  exact ⟨i, beq_iff_eq.mp hi⟩

theorem linear_probe_terminates {cap : Nat} {s : CtrlState cap} (hs : CtrlInv s)
    (start : Fin cap) :
    ∃ k : Nat, k < cap ∧
      s.ctrl ⟨(start.val + k) % cap, Nat.mod_lt _ (Nat.lt_of_lt_of_le (by decide) hs.cap_ge)⟩ = EMPTY := by
  have ⟨target, htarget⟩ := always_has_empty hs
  let k := (target.val + cap - start.val) % cap
  have hcap_pos : cap > 0 := by have := hs.cap_ge; unfold MIN_CAP at this; omega
  have hk_lt : k < cap := Nat.mod_lt _ hcap_pos
  have hidx : (start.val + k) % cap = target.val := by
    have hs_lt : start.val < cap := start.isLt
    have ht_lt : target.val < cap := target.isLt
    dsimp [k]
    rw [Nat.add_mod_mod]
    have heq : start.val + (target.val + cap - start.val) = target.val + cap := by omega
    rw [heq, Nat.add_mod_right, Nat.mod_eq_of_lt ht_lt]
  refine ⟨k, hk_lt, ?_⟩
  have hfin : (⟨(start.val + k) % cap, Nat.mod_lt _ hcap_pos⟩ : Fin cap) = target := by
    ext; exact hidx
  rw [hfin]
  exact htarget

theorem reserve_guarantees_growth_left (len additional k : Nat) (hk : k ≥ 2)
    (hadd : len + additional > 0) (hmax : len + additional ≤ maxLoad (2 ^ k)) :
    let newCap := capForLen (len + additional)
    maxLoad newCap - len ≥ additional := by
  have hb := capForLen_bounds_general (len + additional) k hk hadd hmax
  dsimp only at hb
  have hload := hb.2.2.1
  omega

/-- Rehash inserts a list of entries into a fresh table allocated for `newCap`. -/
def rehashBatch {cap : Nat} (s : CtrlState cap) :
    List (Fin cap × UInt8) → CtrlState cap
  | [] => s
  | (slot, tag) :: rest =>
      rehashBatch {
        ctrl := updateFin s.ctrl slot tag
        init := updateFin s.init slot true
        len := s.len + 1
        growthLeft := s.growthLeft - 1
      } rest

private theorem rehashBatch_preserves_aux {cap : Nat} :
    ∀ (entries : List (Fin cap × UInt8)) (s : CtrlState cap),
      CtrlInv s →
      (∀ p ∈ entries, s.ctrl p.1 = EMPTY ∧ isOccupied p.2 = true) →
      (entries.map Prod.fst).Nodup →
      entries.length ≤ s.growthLeft →
      CtrlInv (rehashBatch s entries) := by
  intro entries
  induction entries with
  | nil =>
      intro s hs _ _ _
      exact hs
  | cons hd tl ih =>
      intro s hs hspec hnodup hlen
      rcases hd with ⟨slot, tag⟩
      simp only [List.map_cons, List.nodup_cons] at hnodup
      have hhd := hspec (slot, tag) (by simp)
      have hgl : s.growthLeft > 0 := by simp at hlen; omega
      have hs' := commit_insert_empty_preserves s hs slot tag hhd.2 hhd.1 hgl
      apply ih _ hs'
      · intro p hp
        have hp_spec := hspec p (List.mem_cons_of_mem _ hp)
        have hne : p.1 ≠ slot := by
          intro heq
          apply hnodup.1
          rw [← heq]
          exact List.mem_map.mpr ⟨p, hp, rfl⟩
        exact ⟨by simp [updateFin, hne, hp_spec.1], hp_spec.2⟩
      · exact hnodup.2
      · simp at hlen ⊢; omega

theorem rehash_complete_preserves (newCap : Nat) (hge : newCap ≥ MIN_CAP) (hp : IsPowerOfTwo newCap)
    (entries : List (Fin newCap × UInt8))
    (htags : ∀ p ∈ entries, isOccupied p.2 = true)
    (hnodup : (entries.map Prod.fst).Nodup)
    (hload : entries.length ≤ maxLoad newCap) :
    CtrlInv (cap := newCap) (rehashBatch {
      ctrl := fun _ => EMPTY
      init := fun _ => false
      len := 0
      growthLeft := maxLoad newCap
    } entries) := by
  apply rehashBatch_preserves_aux entries _ (init_alloc_preserves newCap hge hp)
  · intro p hp_mem
    exact ⟨rfl, htags p hp_mem⟩
  · exact hnodup
  · exact hload

end CompactMap

-- ============================================================================
-- Section 2: RawTree / CompactBTreeMap Invariants (`compact_btree.rs`)
-- ============================================================================

namespace CompactBTree

inductive RBColor
  | red
  | black
  deriving DecidableEq, Repr

inductive RBTree (α : Type)
  | nil
  | node (c : RBColor) (l : RBTree α) (v : α) (r : RBTree α)
  deriving Repr

def isBlack {α : Type} : RBTree α → Bool
  | .nil => true
  | .node .black _ _ _ => true
  | .node .red _ _ _ => false

def inOrder {α : Type} : RBTree α → List α
  | .nil => []
  | .node _ l v r => inOrder l ++ [v] ++ inOrder r

def rotateLeft {α : Type} : RBTree α → RBTree α
  | .node cx a x (.node cy b y c) => .node cy (.node cx a x b) y c
  | t => t

def rotateRight {α : Type} : RBTree α → RBTree α
  | .node cy (.node cx a x b) y c => .node cx a x (.node cy b y c)
  | t => t

theorem rotateLeft_inOrder {α : Type} (t : RBTree α) :
    inOrder (rotateLeft t) = inOrder t := by
  cases t with
  | nil => rfl
  | node cx a x r =>
      cases r with
      | nil => rfl
      | node cy b y c =>
          simp [rotateLeft, inOrder, List.append_assoc]

theorem rotateRight_inOrder {α : Type} (t : RBTree α) :
    inOrder (rotateRight t) = inOrder t := by
  cases t with
  | nil => rfl
  | node cy l y c =>
      cases l with
      | nil => rfl
      | node cx a x b =>
          simp [rotateRight, inOrder, List.append_assoc]

theorem rotateLeft_nodup {α : Type} {t : RBTree α} (h : (inOrder t).Nodup) :
    (inOrder (rotateLeft t)).Nodup := by
  rw [rotateLeft_inOrder]
  exact h

theorem rotateRight_nodup {α : Type} {t : RBTree α} (h : (inOrder t).Nodup) :
    (inOrder (rotateRight t)).Nodup := by
  rw [rotateRight_inOrder]
  exact h

/-- Valid RB-subtree predicate capturing uniform black-height and no red-red violation. -/
inductive ValidRBSubtree {α : Type} : RBTree α → Nat → Prop
  | nil : ValidRBSubtree .nil 0
  | redNode {l r : RBTree α} {v : α} {bh : Nat} :
      isBlack l = true →
      isBlack r = true →
      ValidRBSubtree l bh →
      ValidRBSubtree r bh →
      ValidRBSubtree (.node .red l v r) bh
  | blackNode {l r : RBTree α} {v : α} {bh : Nat} :
      ValidRBSubtree l bh →
      ValidRBSubtree r bh →
      ValidRBSubtree (.node .black l v r) (bh + 1)

theorem delete_fixup_sibling_nonnull {α : Type} {w : RBTree α} {bh : Nat}
    (hw : ValidRBSubtree w bh) (hbh : bh ≥ 1) :
    w ≠ .nil := by
  intro heq
  subst heq
  cases hw
  omega

theorem delete_fixup_red_sibling_children_nonnull {α : Type} {wl wr : RBTree α}
    {v : α} {bh : Nat} (hw : ValidRBSubtree (.node .red wl v wr) bh) (hbh : bh ≥ 1) :
    wl ≠ .nil ∧ wr ≠ .nil := by
  cases hw with
  | redNode _ _ hl hr =>
      exact ⟨delete_fixup_sibling_nonnull hl hbh, delete_fixup_sibling_nonnull hr hbh⟩

-- Arena Slot Partition (`RawTree::links` / free list / `entries`)
structure ArenaState (cap : Nat) where
  live : Fin cap → Bool
  freeList : List (Fin cap)
  occupied : Fin cap → Bool

structure ArenaSlotInv {cap : Nat} (a : ArenaState cap) : Prop where
  free_nodup : a.freeList.Nodup
  occ_eq_live : ∀ i : Fin cap, a.occupied i = true ↔ a.live i = true
  partition : ∀ i : Fin cap, a.live i = true ↔ i ∉ a.freeList

theorem arena_clear_inv :
    ArenaSlotInv (cap := 0) {
      live := fun i : Fin 0 => Fin.elim0 i
      freeList := []
      occupied := fun i : Fin 0 => Fin.elim0 i
    } := by
  refine ⟨List.nodup_nil, ?_, ?_⟩
  · intro i; exact Fin.elim0 i
  · intro i; exact Fin.elim0 i

theorem arena_alloc_free_inv {cap : Nat} (a : ArenaState cap) (ha : ArenaSlotInv a)
    (idx : Fin cap) (rest : List (Fin cap)) (hfree : a.freeList = idx :: rest) :
    ArenaSlotInv {
      live := CompactMap.updateFin a.live idx true
      freeList := rest
      occupied := CompactMap.updateFin a.occupied idx true
    } := by
  have hnodup : rest.Nodup ∧ idx ∉ rest := by
    have h := ha.free_nodup
    rw [hfree, List.nodup_cons] at h
    exact ⟨h.2, h.1⟩
  refine ⟨hnodup.1, ?_, ?_⟩
  · intro i
    by_cases hi : i = idx
    · subst hi; simp [CompactMap.updateFin]
    · simp only [CompactMap.updateFin, hi, ↓reduceIte]
      exact ha.occ_eq_live i
  · intro i
    by_cases hi : i = idx
    · subst hi; simp [CompactMap.updateFin, hnodup.2]
    · simp only [CompactMap.updateFin, hi, ↓reduceIte]
      rw [ha.partition i, hfree, List.mem_cons]
      simp [hi]

theorem arena_remove_to_free_inv {cap : Nat} (a : ArenaState cap) (ha : ArenaSlotInv a)
    (idx : Fin cap) (hlive : a.live idx = true) :
    ArenaSlotInv {
      live := CompactMap.updateFin a.live idx false
      freeList := idx :: a.freeList
      occupied := CompactMap.updateFin a.occupied idx false
    } := by
  have hnot_in : idx ∉ a.freeList := (ha.partition idx).mp hlive
  refine ⟨List.nodup_cons.mpr ⟨hnot_in, ha.free_nodup⟩, ?_, ?_⟩
  · intro i
    by_cases hi : i = idx
    · subst hi; simp [CompactMap.updateFin]
    · simp only [CompactMap.updateFin, hi, ↓reduceIte]
      exact ha.occ_eq_live i
  · intro i
    by_cases hi : i = idx
    · subst hi; simp [CompactMap.updateFin]
    · simp only [CompactMap.updateFin, hi, ↓reduceIte]
      rw [ha.partition i, List.mem_cons]
      simp [hi]

private def castSuccFin {cap : Nat} (i : Fin cap) : Fin (cap + 1) :=
  ⟨i.val, Nat.lt_succ_of_lt i.isLt⟩

private theorem castSuccFin_inj {cap : Nat} {i j : Fin cap} (h : castSuccFin i = castSuccFin j) :
    i = j := by
  ext; exact Fin.mk.inj h

private theorem castSuccFin_ne_last {cap : Nat} (i : Fin cap) :
    castSuccFin i ≠ ⟨cap, Nat.lt_succ_self cap⟩ := by
  intro h
  have := congrArg Fin.val h
  simp [castSuccFin] at this
  exact Nat.ne_of_lt i.isLt this

private def liftBoolFin {cap : Nat} (f : Fin cap → Bool) : Fin (cap + 1) → Bool
  | ⟨v, _⟩ => if h : v < cap then f ⟨v, h⟩ else true

theorem arena_alloc_push_inv {cap : Nat} (a : ArenaState cap) (ha : ArenaSlotInv a) :
    ArenaSlotInv {
      live := liftBoolFin a.live
      freeList := a.freeList.map castSuccFin
      occupied := liftBoolFin a.occupied
    } := by
  refine ⟨?_, ?_, ?_⟩
  · rw [List.Nodup, List.pairwise_map]
    exact ha.free_nodup.imp (fun hne heq => hne (castSuccFin_inj heq))
  · intro ⟨v, hv⟩
    by_cases h : v < cap
    · simp only [liftBoolFin, h, ↓reduceDIte]
      exact ha.occ_eq_live ⟨v, h⟩
    · simp [liftBoolFin, h]
  · intro ⟨v, hv⟩
    by_cases h : v < cap
    · simp only [liftBoolFin, h, ↓reduceDIte]
      rw [ha.partition ⟨v, h⟩]
      constructor
      · intro hnot hin
        rcases List.mem_map.mp hin with ⟨u, hu, heq⟩
        have heqc : castSuccFin u = castSuccFin ⟨v, h⟩ := by
          ext; exact congrArg Fin.val heq
        have huc := castSuccFin_inj heqc
        rw [huc] at hu
        exact hnot hu
      · intro hnot hu
        apply hnot
        refine List.mem_map.mpr ⟨⟨v, h⟩, hu, rfl⟩
    · have hveq : v = cap := by omega
      subst hveq
      simp only [liftBoolFin, Nat.lt_irrefl, ↓reduceDIte, true_iff]
      intro hin
      rcases List.mem_map.mp hin with ⟨u, _, heq⟩
      exact castSuccFin_ne_last u heq

-- Double-ended Iterator Disjointness (`IterMut` / `RangeMut` Soundness)
def nextRank (m : Nat) (r : Fin m) : Option (Fin m) :=
  if h : r.val + 1 < m then some ⟨r.val + 1, h⟩ else none

def prevRank (m : Nat) (r : Fin m) : Option (Fin m) :=
  match r with
  | ⟨0, _⟩ => none
  | ⟨k + 1, hk⟩ => some ⟨k, Nat.lt_of_succ_lt hk⟩

def iterNext (m : Nat) : Option (Fin m) × Option (Fin m) →
    Option (Fin m) × (Option (Fin m) × Option (Fin m))
  | (none, b) => (none, (none, b))
  | (some f, b) =>
      if b = some f then (some f, (none, none))
      else (some f, (nextRank m f, b))

def iterNextBack (m : Nat) : Option (Fin m) × Option (Fin m) →
    Option (Fin m) × (Option (Fin m) × Option (Fin m))
  | (f, none) => (none, (f, none))
  | (f, some b) =>
      if f = some b then (some b, (none, none))
      else (some b, (f, prevRank m b))

def stepIter (m : Nat) (isFront : Bool) (st : Option (Fin m) × Option (Fin m)) :
    Option (Fin m) × (Option (Fin m) × Option (Fin m)) :=
  if isFront then iterNext m st else iterNextBack m st

def runOps (m : Nat) : List Bool → Option (Fin m) × Option (Fin m) → List (Fin m)
  | [], _ => []
  | op :: ops, st =>
      match stepIter m op st with
      | (none, st') => runOps m ops st'
      | (some idx, st') => idx :: runOps m ops st'

/-- Ranks that can STILL be emitted from cursor state `(f, b)`.
    Covers normal `f ≤ b` ranges AND adversarial `f > b` from broken `Ord`! -/
def CanStillEmit {m : Nat} (st : Option (Fin m) × Option (Fin m)) (x : Fin m) : Prop :=
  match st with
  | (none, none) => False
  | (some fv, none) => fv.val ≤ x.val
  | (none, some bv) => x.val ≤ bv.val
  | (some fv, some bv) =>
      if fv.val ≤ bv.val then fv.val ≤ x.val ∧ x.val ≤ bv.val
      else fv.val ≤ x.val ∨ x.val ≤ bv.val

theorem stepIter_none_preserves {m : Nat} {op : Bool} {st st' : Option (Fin m) × Option (Fin m)}
    (h : stepIter m op st = (none, st')) : st' = st := by
  unfold stepIter at h
  rcases st with ⟨f, b⟩
  cases op
  · simp only [Bool.false_eq_true, ↓reduceIte] at h
    cases b with
    | none => simp [iterNextBack] at h; exact h.symm
    | some bv =>
        unfold iterNextBack at h
        by_cases heq : f = some bv
        · simp [heq] at h
        · simp [heq] at h
  · simp only [↓reduceIte] at h
    cases f with
    | none => simp [iterNext] at h; exact h.symm
    | some fv =>
        unfold iterNext at h
        by_cases heq : b = some fv
        · simp [heq] at h
        · simp [heq] at h

theorem iterNext_some_spec {m : Nat} {st st' : Option (Fin m) × Option (Fin m)} {y : Fin m}
    (h : iterNext m st = (some y, st')) :
    CanStillEmit st y ∧
    ¬ CanStillEmit st' y ∧
    (∀ z, CanStillEmit st' z → CanStillEmit st z) := by
  rcases st with ⟨f, b⟩
  cases f with
  | none => simp [iterNext] at h
  | some fv =>
      unfold iterNext at h
      by_cases heq : b = some fv
      · simp only [heq, ↓reduceIte, Prod.mk.injEq, Option.some.injEq] at h
        rcases h with ⟨rfl, rfl⟩
        subst heq
        refine ⟨?_, ?_, fun _ hf => by simp [CanStillEmit] at hf⟩
        · simp [CanStillEmit]
        · simp [CanStillEmit]
      · simp only [heq, ↓reduceIte, Prod.mk.injEq, Option.some.injEq] at h
        rcases h with ⟨rfl, rfl⟩
        cases b with
        | none =>
            refine ⟨by simp [CanStillEmit], ?_, ?_⟩
            · by_cases hlt : fv.val + 1 < m
              · simp [CanStillEmit, nextRank, hlt]
              · simp [CanStillEmit, nextRank, hlt]
            · intro z hz
              by_cases hlt : fv.val + 1 < m
              · simp only [CanStillEmit, nextRank, hlt, ↓reduceDIte] at hz ⊢; omega
              · simp [CanStillEmit, nextRank, hlt] at hz
        | some bv =>
            have hne_val : bv.val ≠ fv.val := by
              intro hval
              apply heq
              congr 1; ext; exact hval
            have hy : CanStillEmit (some fv, some bv) fv := by
              simp only [CanStillEmit]
              split <;> omega
            have hnot : ¬ CanStillEmit (nextRank m fv, some bv) fv := by
              by_cases hlt : fv.val + 1 < m
              · simp only [CanStillEmit, nextRank, hlt, ↓reduceDIte]
                split <;> omega
              · simp only [CanStillEmit, nextRank, hlt, ↓reduceDIte]
                omega
            have hmono : ∀ z, CanStillEmit (nextRank m fv, some bv) z → CanStillEmit (some fv, some bv) z := by
              intro z hz
              by_cases hlt : fv.val + 1 < m
              · simp only [CanStillEmit, nextRank, hlt, ↓reduceDIte] at hz ⊢
                split at hz <;> split <;> omega
              · simp only [CanStillEmit, nextRank, hlt, ↓reduceDIte] at hz ⊢
                split <;> omega
            exact ⟨hy, hnot, hmono⟩

theorem iterNextBack_some_spec {m : Nat} {st st' : Option (Fin m) × Option (Fin m)} {y : Fin m}
    (h : iterNextBack m st = (some y, st')) :
    CanStillEmit st y ∧
    ¬ CanStillEmit st' y ∧
    (∀ z, CanStillEmit st' z → CanStillEmit st z) := by
  rcases st with ⟨f, b⟩
  cases b with
  | none => simp [iterNextBack] at h
  | some bv =>
      unfold iterNextBack at h
      by_cases heq : f = some bv
      · simp only [heq, ↓reduceIte, Prod.mk.injEq, Option.some.injEq] at h
        rcases h with ⟨rfl, rfl⟩
        subst heq
        refine ⟨?_, ?_, fun _ hf => by simp [CanStillEmit] at hf⟩
        · simp [CanStillEmit]
        · simp [CanStillEmit]
      · simp only [heq, ↓reduceIte, Prod.mk.injEq, Option.some.injEq] at h
        rcases h with ⟨rfl, rfl⟩
        cases f with
        | none =>
            rcases bv with ⟨kv, hkv⟩
            cases kv with
            | zero =>
                refine ⟨by simp [CanStillEmit], ?_, ?_⟩
                · simp [CanStillEmit, prevRank]
                · intro z hz
                  simp [CanStillEmit, prevRank] at hz
            | succ k' =>
                refine ⟨by simp [CanStillEmit], ?_, ?_⟩
                · simp [CanStillEmit, prevRank]
                · intro z hz
                  simp only [CanStillEmit, prevRank] at hz ⊢
                  omega
        | some fv =>
            have hne_val : fv.val ≠ bv.val := by
              intro hval
              apply heq
              congr 1; ext; exact hval
            rcases bv with ⟨kv, hkv⟩
            dsimp only at hne_val
            cases kv with
            | zero =>
                have hy : CanStillEmit (some fv, some ⟨0, hkv⟩) ⟨0, hkv⟩ := by
                  simp only [CanStillEmit]
                  split <;> omega
                have hnot : ¬ CanStillEmit (some fv, prevRank m ⟨0, hkv⟩) ⟨0, hkv⟩ := by
                  simp only [CanStillEmit, prevRank]
                  omega
                have hmono : ∀ z, CanStillEmit (some fv, prevRank m ⟨0, hkv⟩) z →
                    CanStillEmit (some fv, some ⟨0, hkv⟩) z := by
                  intro z hz
                  simp only [CanStillEmit, prevRank] at hz ⊢
                  split <;> omega
                exact ⟨hy, hnot, hmono⟩
            | succ k' =>
                have hy : CanStillEmit (some fv, some ⟨k' + 1, hkv⟩) ⟨k' + 1, hkv⟩ := by
                  simp only [CanStillEmit]
                  split <;> omega
                have hnot : ¬ CanStillEmit (some fv, prevRank m ⟨k' + 1, hkv⟩) ⟨k' + 1, hkv⟩ := by
                  simp only [CanStillEmit, prevRank]
                  split <;> omega
                have hmono : ∀ z, CanStillEmit (some fv, prevRank m ⟨k' + 1, hkv⟩) z →
                    CanStillEmit (some fv, some ⟨k' + 1, hkv⟩) z := by
                  intro z hz
                  simp only [CanStillEmit, prevRank] at hz ⊢
                  split at hz <;> split <;> omega
                exact ⟨hy, hnot, hmono⟩

theorem stepIter_some_spec {m : Nat} {op : Bool} {st st' : Option (Fin m) × Option (Fin m)} {y : Fin m}
    (h : stepIter m op st = (some y, st')) :
    CanStillEmit st y ∧ ¬ CanStillEmit st' y ∧ (∀ z, CanStillEmit st' z → CanStillEmit st z) := by
  unfold stepIter at h
  cases op
  · simp only [Bool.false_eq_true, ↓reduceIte] at h
    exact iterNextBack_some_spec h
  · simp only [↓reduceIte] at h
    exact iterNext_some_spec h

theorem mem_runOps_canStillEmit {m : Nat} (ops : List Bool) (st : Option (Fin m) × Option (Fin m)) :
    ∀ x ∈ runOps m ops st, CanStillEmit st x := by
  induction ops generalizing st with
  | nil => intro x hx; cases hx
  | cons op ops ih =>
      intro x hx
      unfold runOps at hx
      cases hs : stepIter m op st with
      | mk oy st' =>
          cases oy with
          | none =>
              rw [hs] at hx
              have hst := stepIter_none_preserves hs
              rw [← hst]
              exact ih st' x hx
          | some y =>
              rw [hs] at hx
              simp only [List.mem_cons] at hx
              have hspec := stepIter_some_spec hs
              rcases hx with rfl | hx_tail
              · exact hspec.1
              · exact hspec.2.2 x (ih st' x hx_tail)

/-- Crown-jewel theorem backing the single `unsafe` dereference in `MutCursor::take_mut`:
    regardless of initial `(front, back)` (including adversarial `front > back` from broken
    `Ord`) and any interleaved sequence of `next`/`next_back`, `runOps` never yields the same
    node rank twice. -/
theorem iter_yields_distinct (m : Nat) (ops : List Bool) (st : Option (Fin m) × Option (Fin m)) :
    (runOps m ops st).Nodup := by
  induction ops generalizing st with
  | nil => exact List.nodup_nil
  | cons op ops ih =>
      unfold runOps
      cases hs : stepIter m op st with
      | mk oy st' =>
          cases oy with
          | none => exact ih st'
          | some y =>
              rw [List.nodup_cons]
              refine ⟨?_, ih st'⟩
              intro hy
              have hcan := mem_runOps_canStillEmit ops st' y hy
              exact (stepIter_some_spec hs).2.1 hcan

theorem iter_fused (m : Nat) (ops : List Bool) :
    runOps m ops (none, none) = [] := by
  induction ops with
  | nil => rfl
  | cons op ops ih =>
      unfold runOps stepIter
      cases op <;> simp [iterNext, iterNextBack, ih]

theorem iter_forward_all_count (m k : Nat) (hk : k ≤ m) :
    (runOps m (List.replicate (m - k) true)
      (if h : k < m then (some ⟨k, h⟩, if hm : m > 0 then some ⟨m - 1, Nat.sub_lt hm (by decide)⟩ else none)
       else (none, none))).length = m - k := by
  match hd : m - k with
  | 0 =>
      simp [runOps]
  | n + 1 =>
      have hk_lt : k < m := by omega
      have hm_pos : m > 0 := by omega
      simp only [hk_lt, hm_pos, ↓reduceDIte, List.replicate_succ, runOps, stepIter, ↓reduceIte,
        iterNext]
      by_cases hlast : k = m - 1
      · have hn0 : n = 0 := by omega
        subst hn0
        have heq_opt : (some (⟨m - 1, Nat.sub_lt hm_pos (by decide)⟩ : Fin m) = some ⟨k, hk_lt⟩) := by
          congr 1; ext; dsimp only; omega
        simp [heq_opt, runOps]
      · have hne_opt : ¬ (some (⟨m - 1, Nat.sub_lt hm_pos (by decide)⟩ : Fin m) = some ⟨k, hk_lt⟩) := by
          intro h
          have hv := congrArg Fin.val (Option.some.inj h)
          dsimp only at hv
          omega
        have hk1_lt : k + 1 < m := by omega
        have hrep : m - (k + 1) = n := by omega
        have hih := iter_forward_all_count m (k + 1) (by omega)
        simp only [hk1_lt, hm_pos, ↓reduceDIte, hrep] at hih
        simp only [hne_opt, ↓reduceIte, nextRank, hk1_lt, ↓reduceDIte, List.length_cons]
        omega

theorem iter_full_exact_count (m : Nat) (hm : m > 0) :
    (runOps m (List.replicate m true)
      (some ⟨0, hm⟩, some ⟨m - 1, Nat.sub_lt hm (by decide)⟩)).length = m := by
  have h := iter_forward_all_count m 0 (Nat.zero_le m)
  simpa [hm] using h

-- Zipper model connecting parent-linked tree navigation (`leftmost`, `rightmost`, `nextNode`, `prevNode`)
-- directly to exact successor / predecessor positions in `inOrder`.
inductive Crumb (α : Type)
  | leftChild (parent : α) (right : RBTree α)
  | rightChild (left : RBTree α) (parent : α)
  deriving Repr

structure Zipper (α : Type) where
  focus : RBTree α
  ctx : List (Crumb α)
  deriving Repr

def plugCrumb {α : Type} (t : RBTree α) : Crumb α → RBTree α
  | .leftChild p r => .node .black t p r
  | .rightChild l p => .node .black l p t

def zipUp {α : Type} (z : Zipper α) : RBTree α :=
  z.ctx.foldl plugCrumb z.focus

def leftmostAux {α : Type} : RBTree α → List (Crumb α) → Option (Zipper α)
  | .nil, _ => none
  | .node c .nil v r, ctx => some ⟨.node c .nil v r, ctx⟩
  | .node _ (.node cl ll vl rl) v r, ctx =>
      leftmostAux (.node cl ll vl rl) (.leftChild v r :: ctx)

def rightmostAux {α : Type} : RBTree α → List (Crumb α) → Option (Zipper α)
  | .nil, _ => none
  | .node c l v .nil, ctx => some ⟨.node c l v .nil, ctx⟩
  | .node _ l v (.node cr lr vr rr), ctx =>
      rightmostAux (.node cr lr vr rr) (.rightChild l v :: ctx)

def ascendRight {α : Type} : List (Crumb α) → Option (Zipper α)
  | [] => none
  | .leftChild p r :: ctx => some ⟨.node .black .nil p r, ctx⟩
  | .rightChild _ _ :: ctx => ascendRight ctx

/-- Exact structural counterpart of `RawTree::next_node`.
    Notice when `focus = .node _ l v r`, `ctx` stores `(v_ctx)` up to root; we track
    only the list decomposition (`leftCtx ++ [cur] ++ rightCtx`). -/
def ctxLeft {α : Type} : List (Crumb α) → List α
  | [] => []
  | .leftChild _ _ :: ctx => ctxLeft ctx
  | .rightChild l p :: ctx => ctxLeft ctx ++ inOrder l ++ [p]

def ctxRight {α : Type} : List (Crumb α) → List α
  | [] => []
  | .leftChild p r :: ctx => [p] ++ inOrder r ++ ctxRight ctx
  | .rightChild _ _ :: ctx => ctxRight ctx

theorem ctx_split_inOrder {α : Type} (ctx : List (Crumb α)) (t : RBTree α) :
    inOrder (zipUp ⟨t, ctx⟩) = ctxLeft ctx ++ inOrder t ++ ctxRight ctx := by
  induction ctx generalizing t with
  | nil => simp [zipUp, ctxLeft, ctxRight]
  | cons c rest ih =>
      simp only [zipUp, List.foldl_cons] at ih ⊢
      cases c with
      | leftChild p r =>
          rw [ih (plugCrumb t (.leftChild p r))]
          simp [plugCrumb, inOrder, ctxLeft, ctxRight, List.append_assoc]
      | rightChild l p =>
          rw [ih (plugCrumb t (.rightChild l p))]
          simp [plugCrumb, inOrder, ctxLeft, ctxRight, List.append_assoc]

theorem leftmostAux_inOrder_split {α : Type} (t : RBTree α) (ctx : List (Crumb α)) :
    match leftmostAux t ctx with
    | none => t = .nil
    | some z =>
        ∃ v r, z.focus = .node .red .nil v r ∨ z.focus = .node .black .nil v r := by
  cases t with
  | nil => simp [leftmostAux]
  | node c l v r =>
      cases l with
      | nil =>
          cases c <;> simp [leftmostAux]
      | node cl ll vl rl =>
          simpa [leftmostAux] using leftmostAux_inOrder_split (.node cl ll vl rl) (.leftChild v r :: ctx)

def climbRight {α : Type} : List (Crumb α) → Option α
  | [] => none
  | .leftChild p _ :: _ => some p
  | .rightChild _ _ :: rest => climbRight rest

def leftmostHead {α : Type} (t : RBTree α) (ctx : List (Crumb α)) : Option α :=
  match leftmostAux t ctx with
  | some ⟨.node _ _ v _, _⟩ => some v
  | some ⟨.nil, _⟩ => none
  | none => none

def nextValueSpec {α : Type} (r : RBTree α) (ctx : List (Crumb α)) : Option α :=
  (inOrder r ++ ctxRight ctx).head?

def nextByNav {α : Type} (r : RBTree α) (ctx : List (Crumb α)) : Option α :=
  match leftmostHead r ctx with
  | some v => some v
  | none => climbRight ctx

theorem leftmostHead_head {α : Type} (t : RBTree α) (ctx : List (Crumb α)) :
    leftmostHead t ctx = (inOrder t).head? := by
  unfold leftmostHead
  cases t with
  | nil => simp [leftmostAux, inOrder]
  | node c l v r =>
      cases l with
      | nil => simp [leftmostAux, inOrder]
      | node cl ll vl rl =>
          have hrec := leftmostHead_head (.node cl ll vl rl) (.leftChild v r :: ctx)
          unfold leftmostHead at hrec
          simp only [leftmostAux] at hrec ⊢
          rw [hrec]
          simp only [inOrder, List.append_assoc, List.head?_append]
          cases hc : (inOrder (.node cl ll vl rl)).head? with
          | none =>
              exfalso
              have hne : inOrder (.node cl ll vl rl) ≠ [] := by simp [inOrder]
              exact hne (List.head?_eq_none_iff.mp hc)
          | some _ => simp

theorem climbRight_head {α : Type} (ctx : List (Crumb α)) :
    climbRight ctx = (ctxRight ctx).head? := by
  induction ctx with
  | nil => simp [climbRight, ctxRight]
  | cons c rest ih =>
      cases c with
      | leftChild p r => simp [climbRight, ctxRight]
      | rightChild l p => simpa [climbRight, ctxRight] using ih

theorem nextNode_spec {α : Type} (r : RBTree α) (ctx : List (Crumb α)) :
    nextByNav r ctx = nextValueSpec r ctx := by
  unfold nextByNav nextValueSpec
  rw [leftmostHead_head, climbRight_head, List.head?_append]
  cases (inOrder r).head? <;> simp

def prevValueSpec {α : Type} (l : RBTree α) (ctx : List (Crumb α)) : Option α :=
  (ctxLeft ctx ++ inOrder l).getLast?

def rightmostHead {α : Type} (t : RBTree α) (ctx : List (Crumb α)) : Option α :=
  match rightmostAux t ctx with
  | some ⟨.node _ _ v _, _⟩ => some v
  | some ⟨.nil, _⟩ => none
  | none => none

def climbLeft {α : Type} : List (Crumb α) → Option α
  | [] => none
  | .rightChild _ p :: _ => some p
  | .leftChild _ _ :: rest => climbLeft rest

def prevByNav {α : Type} (l : RBTree α) (ctx : List (Crumb α)) : Option α :=
  match rightmostHead l ctx with
  | some v => some v
  | none => climbLeft ctx

private theorem inOrder_node_ne_nil {α : Type} (c : RBColor) (l : RBTree α) (v : α) (r : RBTree α) :
    inOrder (.node c l v r) ≠ [] := by
  simp [inOrder]

theorem rightmostHead_last {α : Type} (t : RBTree α) (ctx : List (Crumb α)) :
    rightmostHead t ctx = (inOrder t).getLast? := by
  unfold rightmostHead
  cases t with
  | nil => simp [rightmostAux, inOrder]
  | node c l v r =>
      cases r with
      | nil => simp [rightmostAux, inOrder]
      | node cr lr vr rr =>
          have hrec := rightmostHead_last (.node cr lr vr rr) (.rightChild l v :: ctx)
          unfold rightmostHead at hrec
          simp only [rightmostAux] at hrec ⊢
          rw [hrec]
          simp only [inOrder, List.append_assoc, List.getLast?_append]
          have hne : inOrder (.node cr lr vr rr) ≠ [] := inOrder_node_ne_nil cr lr vr rr
          cases hlast : (inOrder (.node cr lr vr rr)).getLast? with
          | none =>
              exfalso
              exact hne (List.getLast?_eq_none_iff.mp hlast)
          | some lastv => simp

theorem climbLeft_last {α : Type} (ctx : List (Crumb α)) :
    climbLeft ctx = (ctxLeft ctx).getLast? := by
  induction ctx with
  | nil => simp [climbLeft, ctxLeft]
  | cons c rest ih =>
      cases c with
      | leftChild p r => simpa [climbLeft, ctxLeft] using ih
      | rightChild l p => simp [climbLeft, ctxLeft, List.append_assoc]

theorem prevNode_spec {α : Type} (l : RBTree α) (ctx : List (Crumb α)) :
    prevByNav l ctx = prevValueSpec l ctx := by
  unfold prevByNav prevValueSpec
  rw [rightmostHead_last, climbLeft_last, List.getLast?_append]
  cases h : (inOrder l).getLast? <;> simp

end CompactBTree

-- ============================================================================
-- Section 3: CompactSort Permutation & Cycle Decomposition (`compact_sort.rs`)
-- ============================================================================

namespace CompactSort

def setAt {α : Type} : List α → Nat → α → List α
  | [], _, _ => []
  | _ :: xs, 0, v => v :: xs
  | x :: xs, n + 1, v => x :: setAt xs n v

def swapAt {α : Type} (xs : List α) (i j : Nat) : List α :=
  if hi : i < xs.length then
    if hj : j < xs.length then
      let vi := xs[i]
      let vj := xs[j]
      setAt (setAt xs i vj) j vi
    else xs
  else xs

theorem setAt_length {α : Type} (xs : List α) (i : Nat) (v : α) :
    (setAt xs i v).length = xs.length := by
  induction xs generalizing i with
  | nil => rfl
  | cons x xs ih =>
      cases i with
      | zero => simp [setAt]
      | succ n => simp [setAt, ih]

theorem setAt_getElem_self {α : Type} (xs : List α) (i : Nat) (v : α) (hi : i < xs.length) :
    (setAt xs i v)[i]'(by rw [setAt_length]; exact hi) = v := by
  induction xs generalizing i with
  | nil => cases hi
  | cons x xs ih =>
      cases i with
      | zero => simp [setAt]
      | succ n => exact ih n (Nat.lt_of_succ_lt_succ hi)

theorem setAt_getElem_ne {α : Type} (xs : List α) (i j : Nat) (v : α)
    (hi : i < xs.length) (hj : j < xs.length) (hne : j ≠ i) :
    (setAt xs i v)[j]'(by rw [setAt_length]; exact hj) = xs[j]'hj := by
  induction xs generalizing i j with
  | nil => cases hi
  | cons x xs ih =>
      cases i <;> cases j
      · contradiction
      · simp [setAt]
      · simp [setAt]
      · exact ih _ _ (Nat.lt_of_succ_lt_succ hi) (Nat.lt_of_succ_lt_succ hj) (by omega)

theorem setAt_same {α : Type} (xs : List α) (i : Nat) (hi : i < xs.length) :
    setAt xs i xs[i] = xs := by
  induction xs generalizing i with
  | nil => cases hi
  | cons x xs ih =>
      cases i with
      | zero => simp [setAt]
      | succ n => simp [setAt, ih]

theorem perm_setAt_replace {α : Type} (xs : List α) (i : Nat) (v : α)
    (hi : i < xs.length) :
    List.Perm (v :: xs) (xs[i] :: setAt xs i v) := by
  induction xs generalizing i with
  | nil => cases hi
  | cons x xs ih =>
      cases i with
      | zero =>
          simp only [setAt, List.getElem_cons_zero]
          exact List.Perm.swap x v xs
      | succ n =>
          have hn : n < xs.length := Nat.lt_of_succ_lt_succ hi
          simp only [setAt, List.getElem_cons_succ]
          have hsub := ih n hn
          exact ((List.Perm.swap x v xs).trans (hsub.cons x)).trans
            (List.Perm.swap xs[n] x (setAt xs n v))

theorem swapAt_perm {α : Type} (xs : List α) (i j : Nat) :
    List.Perm (swapAt xs i j) xs := by
  unfold swapAt
  by_cases hi : i < xs.length
  · by_cases hj : j < xs.length
    · simp only [hi, hj, ↓reduceDIte]
      by_cases heq : i = j
      · subst heq
        rw [setAt_same xs i hi, setAt_same xs i hi]
      · have hj' : j < (setAt xs i xs[j]).length := by rw [setAt_length]; exact hj
        have hstep1 := perm_setAt_replace xs i xs[j] hi
        have hstep2 := perm_setAt_replace (setAt xs i xs[j]) j xs[i] hj'
        have hget : (setAt xs i xs[j])[j]'hj' = xs[j] :=
          setAt_getElem_ne xs i j xs[j] hi hj (Ne.symm heq)
        rw [hget] at hstep2
        have h12 : List.Perm (xs[i] :: xs[j] :: setAt (setAt xs i xs[j]) j xs[i])
            (xs[i] :: xs[j] :: xs) :=
          (hstep2.symm.cons xs[i]).trans (hstep1.symm.cons xs[i])
        have hdrop1 : List.Perm (xs[j] :: setAt (setAt xs i xs[j]) j xs[i]) (xs[j] :: xs) :=
          List.Perm.cons_inv h12
        exact List.Perm.cons_inv hdrop1
    · simp [hi, hj]
  · simp [hi]

def mergeSorted {α : Type} (cmp : α → α → Bool) : List α → List α → List α
  | [], ys => ys
  | xs, [] => xs
  | x :: xs, y :: ys =>
      if cmp x y then x :: mergeSorted cmp xs (y :: ys)
      else y :: mergeSorted cmp (x :: xs) ys

theorem merge_preserves_perm {α : Type} (cmp : α → α → Bool) (xs ys : List α) :
    List.Perm (mergeSorted cmp xs ys) (xs ++ ys) := by
  match xs, ys with
  | [], ys => simp [mergeSorted]
  | x :: xs, [] => simp [mergeSorted]
  | x :: xs, y :: ys =>
      unfold mergeSorted
      split
      · simpa using (merge_preserves_perm cmp xs (y :: ys)).cons x
      · have ih := merge_preserves_perm cmp (x :: xs) ys
        exact (ih.cons y).trans List.perm_middle.symm

-- Cycle decomposition of a finite permutation `f : Fin n → Fin n`
def iterPow {n : Nat} (f : Fin n → Fin n) : Nat → Fin n → Fin n
  | 0, x => x
  | k + 1, x => f (iterPow f k x)

theorem iterPow_add {n : Nat} (f : Fin n → Fin n) (a b : Nat) (x : Fin n) :
    iterPow f (a + b) x = iterPow f a (iterPow f b x) := by
  induction a with
  | zero => simp [iterPow]
  | succ k ih => simp [Nat.succ_add, iterPow, ih]

private theorem iterPow_inj {n : Nat} {f : Fin n → Fin n} (hinj : Function.Injective f) (k : Nat) :
    Function.Injective (iterPow f k) := by
  induction k with
  | zero => intro x y h; exact h
  | succ k ih =>
      intro x y h
      exact ih (hinj h)

/-- Pigeonhole on `List (Fin n)`: a `Nodup` list of `Fin n` has length `≤ n`. -/
theorem nodup_fin_length_le (n : Nat) :
    ∀ (xs : List (Fin n)), xs.Nodup → ∀ (univ : List (Fin n)),
      (∀ x ∈ xs, x ∈ univ) → xs.length ≤ univ.length := by
  intro xs hnodup univ hsub
  induction xs generalizing univ with
  | nil => simp
  | cons a t ih =>
      simp only [List.nodup_cons] at hnodup
      have ha_mem : a ∈ univ := hsub a (by simp)
      let univ' := univ.erase a
      have ht_sub : ∀ x ∈ t, x ∈ univ' := by
        intro x hx
        have hne : x ≠ a := fun heq => hnodup.1 (heq ▸ hx)
        exact (List.mem_erase_of_ne hne).mpr (hsub x (List.mem_cons_of_mem _ hx))
      have hlen_le := ih hnodup.2 univ' ht_sub
      have herase : univ'.length = univ.length - 1 := List.length_erase_of_mem ha_mem
      have hpos : univ.length ≥ 1 := List.length_pos_of_mem ha_mem
      rw [herase] at hlen_le
      simp only [List.length_cons]
      omega

private theorem nodup_append_singleton {α : Type} (xs : List α) (y : α)
    (hxs : xs.Nodup) (hy : y ∉ xs) : (xs ++ [y]).Nodup := by
  induction xs with
  | nil => simp
  | cons x xs ih =>
      simp only [List.nodup_cons, List.mem_cons, not_or] at hxs hy
      simp only [List.cons_append, List.nodup_cons, List.mem_append, List.mem_singleton, not_or]
      exact ⟨⟨hxs.1, fun heq => hy.1 heq.symm⟩, ih hxs.2 hy.2⟩

private theorem range_map_nodup_of_inj_lt {α : Type} (g : Nat → α) (m : Nat)
    (hinj : ∀ i j, i < j → j < m → g i ≠ g j) : ((List.range m).map g).Nodup := by
  induction m with
  | zero => simp
  | succ m ih =>
      rw [List.range_succ, List.map_append, List.map_singleton]
      apply nodup_append_singleton
      · exact ih (fun i j hij hjm => hinj i j hij (Nat.lt_succ_of_lt hjm))
      · intro hmem
        rcases List.mem_map.mp hmem with ⟨i, hi, heq⟩
        rw [List.mem_range] at hi
        exact hinj i m hi (Nat.lt_succ_self m) heq

private theorem range_map_not_nodup {α : Type} (g : Nat → α) :
    ∀ m : Nat, ¬ ((List.range m).map g).Nodup →
      ∃ a b, a < b ∧ b < m ∧ g a = g b := by
  intro m
  induction m with
  | zero => intro h; exact absurd List.nodup_nil h
  | succ m ih =>
      intro hnot
      rw [List.range_succ, List.map_append, List.map_singleton] at hnot
      by_cases hsub : ((List.range m).map g).Nodup
      · have hmem : g m ∈ (List.range m).map g := by
          by_cases hin : g m ∈ (List.range m).map g
          · exact hin
          · exact absurd (nodup_append_singleton _ _ hsub hin) hnot
        rcases List.mem_map.mp hmem with ⟨a, ha_rng, ha_eq⟩
        rw [List.mem_range] at ha_rng
        exact ⟨a, m, ha_rng, Nat.lt_succ_self m, ha_eq⟩
      · rcases ih hsub with ⟨a, b, hab, hbm, heq⟩
        exact ⟨a, b, hab, Nat.lt_succ_of_lt hbm, heq⟩

theorem orbit_has_repeat {n : Nat} (f : Fin n → Fin n) (x : Fin n) :
    ∃ a b : Nat, a < b ∧ b ≤ n ∧ iterPow f a x = iterPow f b x := by
  let seq := (List.range (n + 1)).map (fun k => iterPow f k x)
  have hlen : seq.length = n + 1 := by simp [seq]
  have hnot : ¬ seq.Nodup := by
    intro hnodup
    have hle := nodup_fin_length_le n seq hnodup (List.finRange n) (fun y _ => List.mem_finRange y)
    rw [hlen, List.length_finRange] at hle
    omega
  rcases range_map_not_nodup (fun k => iterPow f k x) (n + 1) hnot with ⟨a, b, hab, hbn, heq⟩
  exact ⟨a, b, hab, Nat.lt_succ_iff.mp hbn, heq⟩

private theorem iterPow_cancel_left {n : Nat} {f : Fin n → Fin n} (hinj : Function.Injective f)
    {a b : Nat} (hle : a ≤ b) (x : Fin n) (h : iterPow f a x = iterPow f b x) :
    iterPow f (b - a) x = x := by
  have hsplit : b = (b - a) + a := by omega
  rw [hsplit] at h
  have hadd : iterPow f a (iterPow f (b - a) x) = iterPow f a x := by
    rw [← iterPow_add, Nat.add_comm a (b - a)]
    exact h.symm
  exact iterPow_inj hinj a hadd

/-- Constructive minimal witness search on `[lo .. lo + rem]`. -/
private def findMinWitness (P : Nat → Bool) (lo : Nat) : Nat → Nat
  | 0 => lo
  | rem + 1 => if P lo then lo else findMinWitness P (lo + 1) rem

private theorem findMinWitness_spec (P : Nat → Bool) (lo rem : Nat)
    (hex : ∃ k, lo ≤ k ∧ k ≤ lo + rem ∧ P k = true) :
    let w := findMinWitness P lo rem
    lo ≤ w ∧ w ≤ lo + rem ∧ P w = true ∧ ∀ q, lo ≤ q → q < w → P q = false := by
  induction rem generalizing lo with
  | zero =>
      rcases hex with ⟨k, hk1, hk2, hpk⟩
      have heq : k = lo := by omega
      subst heq
      simp only [findMinWitness]
      exact ⟨Nat.le_refl _, Nat.le_refl _, hpk, fun q h1 h2 => by omega⟩
  | succ rem ih =>
      cases hp : P lo with
      | true =>
          simp only [findMinWitness, hp, ↓reduceIte]
          exact ⟨Nat.le_refl _, by omega, by simp, fun q h1 h2 => by omega⟩
      | false =>
          have hex' : ∃ k, lo + 1 ≤ k ∧ k ≤ (lo + 1) + rem ∧ P k = true := by
            rcases hex with ⟨k, hk1, hk2, hpk⟩
            have hne : k ≠ lo := fun heq => by rw [heq, hp] at hpk; contradiction
            exact ⟨k, by omega, by omega, hpk⟩
          have hih := ih (lo + 1) hex'
          dsimp only at hih ⊢
          simp only [findMinWitness, hp, Bool.false_eq_true, ↓reduceIte]
          refine ⟨by omega, by omega, hih.2.2.1, fun q h1 h2 => ?_⟩
          by_cases hq : q = lo
          · subst hq; exact hp
          · exact hih.2.2.2 q (by omega) h2

/-- Every injective endofunction `f : Fin n → Fin n` (hence every permutation applied by
    `mergesort_indices` cycle swaps) returns every `x` to `x` at some positive period
    `1 ≤ p ≤ n`, visits each index in that cycle strictly once (`Nodup`), and keeps
    unrelated orbits disjoint. -/
theorem apply_cycles_visits_all_once {n : Nat} (f : Fin n → Fin n)
    (hinj : Function.Injective f) (x : Fin n) :
    ∃ p : Nat, 1 ≤ p ∧ p ≤ n ∧
      iterPow f p x = x ∧
      ((List.range p).map (fun k => iterPow f k x)).Nodup := by
  have ⟨a, b, hab, hbn, heq⟩ := orbit_has_repeat f x
  have hret : ∃ p : Nat, 1 ≤ p ∧ p ≤ n ∧ iterPow f p x = x :=
    ⟨b - a, by omega, by omega, iterPow_cancel_left hinj (Nat.le_of_lt hab) x heq⟩
  have hn_pos : n ≥ 1 := by omega
  let P (k : Nat) : Bool := decide (iterPow f k x = x)
  have hex : ∃ k, 1 ≤ k ∧ k ≤ 1 + (n - 1) ∧ P k = true := by
    rcases hret with ⟨q, hq1, hqn, hqeq⟩
    exact ⟨q, hq1, by omega, decide_eq_true hqeq⟩
  have hmin := findMinWitness_spec P 1 (n - 1) hex
  let p := findMinWitness P 1 (n - 1)
  have hp1 : 1 ≤ p := hmin.1
  have hpn : p ≤ n := by have := hmin.2.1; omega
  have hpeq : iterPow f p x = x := of_decide_eq_true hmin.2.2.1
  refine ⟨p, hp1, hpn, hpeq, ?_⟩
  apply range_map_nodup_of_inj_lt
  intro i j hij hj_lt hcol
  have hdiff := iterPow_cancel_left hinj (Nat.le_of_lt hij) x hcol
  have hfalse := hmin.2.2.2 (j - i) (by omega) (by omega)
  have htrue : P (j - i) = true := decide_eq_true hdiff
  rw [htrue] at hfalse
  contradiction

theorem distinct_orbits_disjoint {n : Nat} (f : Fin n → Fin n) (hinj : Function.Injective f)
    {x y : Fin n} (hnot_xy : ∀ k, iterPow f k x ≠ y) (hnot_yx : ∀ k, iterPow f k y ≠ x) :
    ∀ a b, iterPow f a x ≠ iterPow f b y := by
  intro a b hcol
  cases Nat.le_total a b with
  | inl hab =>
      have heq : iterPow f a x = iterPow f a (iterPow f (b - a) y) := by
        rw [← iterPow_add, Nat.add_sub_cancel' hab]
        exact hcol
      exact hnot_yx (b - a) (iterPow_inj hinj a heq).symm
  | inr hba =>
      have heq : iterPow f b (iterPow f (a - b) x) = iterPow f b y := by
        rw [← iterPow_add, Nat.add_sub_cancel' hba]
        exact hcol
      exact hnot_xy (a - b) (iterPow_inj hinj b heq)

end CompactSort
end CompactCollections

-- ============================================================================
-- Axiom Verification (must print ONLY standard Lean axioms; zero `sorryAx`)
-- ============================================================================

#print axioms CompactCollections.CompactMap.h2_64_ge_128
#print axioms CompactCollections.CompactMap.h2_32_ge_128
#print axioms CompactCollections.CompactMap.capForLen_bounds_32
#print axioms CompactCollections.CompactMap.capForLen_bounds_64
#print axioms CompactCollections.CompactMap.init_alloc_preserves
#print axioms CompactCollections.CompactMap.commit_insert_empty_preserves
#print axioms CompactCollections.CompactMap.commit_insert_deleted_preserves
#print axioms CompactCollections.CompactMap.mark_deleted_preserves
#print axioms CompactCollections.CompactMap.reset_empty_preserves
#print axioms CompactCollections.CompactMap.rehash_complete_preserves
#print axioms CompactCollections.CompactMap.always_has_empty
#print axioms CompactCollections.CompactMap.linear_probe_terminates
#print axioms CompactCollections.CompactMap.reserve_guarantees_growth_left

#print axioms CompactCollections.CompactBTree.rotateLeft_nodup
#print axioms CompactCollections.CompactBTree.rotateRight_nodup
#print axioms CompactCollections.CompactBTree.delete_fixup_sibling_nonnull
#print axioms CompactCollections.CompactBTree.delete_fixup_red_sibling_children_nonnull
#print axioms CompactCollections.CompactBTree.arena_clear_inv
#print axioms CompactCollections.CompactBTree.arena_alloc_free_inv
#print axioms CompactCollections.CompactBTree.arena_remove_to_free_inv
#print axioms CompactCollections.CompactBTree.arena_alloc_push_inv
#print axioms CompactCollections.CompactBTree.iter_yields_distinct
#print axioms CompactCollections.CompactBTree.iter_fused
#print axioms CompactCollections.CompactBTree.iter_full_exact_count
#print axioms CompactCollections.CompactBTree.nextNode_spec
#print axioms CompactCollections.CompactBTree.prevNode_spec

#print axioms CompactCollections.CompactSort.swapAt_perm
#print axioms CompactCollections.CompactSort.merge_preserves_perm
#print axioms CompactCollections.CompactSort.apply_cycles_visits_all_once
#print axioms CompactCollections.CompactSort.distinct_orbits_disjoint
