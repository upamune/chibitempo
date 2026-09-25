import { defineConfig } from '@hey-api/openapi-ts';

/**
 * Generates the low-level HTTP client in `src/gen/` from the server's OpenAPI
 * document. Run `npm run generate` after changing the Rust API; never edit the
 * generated files by hand.
 */
export default defineConfig({
  input: '../../openapi.json',
  output: {
    path: 'src/gen',
    importFileExtension: '.js',
  },
  plugins: [
    '@hey-api/client-fetch',
    '@hey-api/typescript',
    {
      name: '@hey-api/sdk',
      operations: {
        strategy: 'single',
        containerName: 'ChibitempoApi',
        methods: 'instance',
      },
    },
  ],
});
