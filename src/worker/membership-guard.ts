// D1 rolls back the complete batch if this named CHECK fails. A successful
// precondition inserts zero rows. Conditions are SQL from the caller, values are bound.
export function membershipGuard(db: D1Database, condition: string, ...values: (string | number | null)[]) {
  return db.prepare(`INSERT INTO membership_preconditions (matched) SELECT 0 WHERE (${condition}) IS NOT TRUE`).bind(...values);
}

export function isMembershipConflict(error: unknown): boolean {
  return error instanceof Error && (error.message.includes('CHECK constraint failed: membership_changed') || isMembershipConflict(error.cause));
}
