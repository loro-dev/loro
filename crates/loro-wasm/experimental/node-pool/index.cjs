"use strict";
const { createDocPool } = require("./pool.cjs");
const { TemporaryStorage } = require("./disk.cjs");

// Each pool owns one file. Closing the pool discards all temporary records.
function createNodeDocPool({ capacity, largeImportBytes, dir } = {}) {
  const storage = new TemporaryStorage(dir);
  try {
    return createDocPool(storage, { capacity, largeImportBytes });
  } catch (error) {
    storage.close();
    throw error;
  }
}
module.exports = { createNodeDocPool };
