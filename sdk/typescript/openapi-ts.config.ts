import { defineConfig } from '@hey-api/openapi-ts';

/**
 * Generates the low-level HTTP client in `src/gen/` from the server's OpenAPI
 * document. Run `npm run generate` after changing openapi.json; never edit the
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
    {
      name: '@hey-api/typescript',
      // Operation result aliases get a `Result` suffix so they do not collide
      // with schemas named `…Response` (e.g. `StartRunResponse`).
      responses: { response: '{{name}}Result' },
    },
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
