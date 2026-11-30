// Execute the Worker's D1 SQL directly on a fresh SQLite database, including atomic batches.
export function databaseBinding(sqlite) {
  function prepare(sql, parameters = []) {
    const stmt = sqlite.prepare(sql);
    const execute = () => {
      if (!stmt.columns().length) return { results: [], meta: stmt.run(...parameters) };
      const results = stmt.all(...parameters);
      return { results, meta: { changes: sqlite.prepare('SELECT changes() AS n').get().n } };
    };
    return {
      bind: (...values) => prepare(sql, values),
      first: async column => {
        const row = stmt.get(...parameters);
        return (column === undefined ? row : row?.[column]) ?? null;
      },
      all: async () => ({ results: stmt.all(...parameters) }),
      run: async () => execute(),
      execute,
    };
  }
  return {
    prepare,
    async batch(statements) {
      sqlite.exec('BEGIN');
      try {
        const results = statements.map(statement => statement.execute());
        sqlite.exec('COMMIT');
        return results;
      } catch (error) {
        sqlite.exec('ROLLBACK');
        throw error;
      }
    },
  };
}
