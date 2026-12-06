import typescript from '@rollup/plugin-typescript';
import { nodeResolve } from '@rollup/plugin-node-resolve';
import { wasm } from '@rollup/plugin-wasm';

const createBase64Config = (inputPath, outputDir, syncWasmPath, wasmDtsPath) => ({
    input: {
        'index': inputPath,
    },
    output: {
        dir: outputDir,
        format: 'es',
        sourcemap: false,
        entryFileNames: '[name].js',
    },
    plugins: [
        typescript({
            tsconfig: 'tsconfig.json',
            compilerOptions: {
                target: 'ES2020',
                declaration: true,
                outDir: outputDir,
                paths: {
                    'loro-wasm': [wasmDtsPath],
                },
            },
            exclude: ['tests/**/*', 'vite.config.*']
        }),
        nodeResolve(),
        wasm({
            maxFileSize: 1024 * 1024 * 10,
            sync: ["*", "loro_wasm_bg.wasm", syncWasmPath]
        }),
    ]
});

export default [
    createBase64Config('bundler/index.js', 'base64', 'bundler/loro_wasm_bg.wasm', './nodejs/loro_wasm.d.ts'),
    createBase64Config('min/bundler/index.js', 'min/base64', 'min/bundler/loro_wasm_bg.wasm', './min/nodejs/loro_wasm.d.ts'),
];
