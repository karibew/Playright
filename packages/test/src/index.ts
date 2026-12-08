import type { PlayRightConfig } from './types.ts';

export { expect } from './expect.ts';
export { test } from './runner.ts';
export type {
  APIRequestContext,
  APIResponse,
  AriaRole,
  BrowserContext,
  BuiltinFixtures,
  ByRoleOptions,
  ClickOptions,
  Locator,
  Page,
  PlayRightConfig,
  PlayRightProject,
  PlayRightUseOptions,
  Request,
  Response,
  Route,
  TestInfo,
  VisualDiffOptions,
} from './types.ts';

export function defineConfig(config: PlayRightConfig): PlayRightConfig {
  return config;
}
