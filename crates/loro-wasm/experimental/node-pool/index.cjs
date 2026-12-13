"use strict";
const loro = require("../../nodejs/index.js");
const { createDocPool } = require("./pool.cjs");
const { TemporaryStorage } = require("./disk.cjs");

// Each pool owns one file. Closing the pool discards all temporary records.
function createNodeDocPool({ capacity, largeImportBytes, dir } = {}) {
  const storage = new TemporaryStorage(dir);
  try {
    return createDocPool(loro, storage, { capacity, large: largeImportBytes });
  } catch (error) {
    storage.close();
    throw error;
  }
}
module.exports = { createNodeDocPool };
