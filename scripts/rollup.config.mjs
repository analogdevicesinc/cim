import terser from '@rollup/plugin-terser'

export default {
  input: 'scripts/site.js',
  output: {
    file: 'docs/sources/custom.umd.js',
    format: 'umd',
    sourcemap: true,
  },
  plugins: [terser()],
}
