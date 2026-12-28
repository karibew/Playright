import type {
  BinaryBuffer,
  PlayRightConfig,
  PlayRightProject,
  PlayRightUseOptions,
  PlayRightWebServer,
  TestAnnotation,
} from './types.ts';

export interface Location {
  file: string;
  line: number;
  column: number;
}

export interface TestError {
  location?: Location;
  message?: string;
  snippet?: string;
  stack?: string;
  value?: string;
}

export type TestStatus = 'passed' | 'failed' | 'timedOut' | 'skipped' | 'interrupted';

export interface TestStep {
  annotations: TestAnnotation[];
  attachments: Array<{
    name: string;
    contentType: string;
    path?: string;
    body?: BinaryBuffer;
  }>;
  category: string;
  duration: number;
  error?: TestError;
  location?: Location;
  parent?: TestStep;
  startTime: Date;
  steps: TestStep[];
  title: string;
  titlePath(): string[];
}

export interface TestResult {
  annotations: TestAnnotation[];
  attachments: Array<{
    name: string;
    contentType: string;
    path?: string;
    body?: BinaryBuffer;
  }>;
  duration: number;
  error?: TestError;
  errors: TestError[];
  parallelIndex: number;
  retry: number;
  startTime: Date;
  status: TestStatus;
  stderr: Array<string | BinaryBuffer>;
  stdout: Array<string | BinaryBuffer>;
  steps: TestStep[];
  workerIndex: number;
}

export interface TestCase {
  annotations: TestAnnotation[];
  expectedStatus: TestStatus;
  id: string;
  location: Location;
  ok(): boolean;
  outcome(): 'skipped' | 'expected' | 'unexpected' | 'flaky';
  parent: Suite;
  repeatEachIndex: number;
  results: TestResult[];
  retries: number;
  tags: string[];
  timeout: number;
  title: string;
  titlePath(): string[];
  type: 'test';
}

export interface FullProject
  extends Omit<
    PlayRightProject,
    | 'name'
    | 'testDir'
    | 'outputDir'
    | 'snapshotDir'
    | 'retries'
    | 'timeout'
    | 'repeatEach'
    | 'grep'
    | 'grepInvert'
    | 'testMatch'
    | 'testIgnore'
    | 'dependencies'
    | 'use'
  > {
  dependencies: string[];
  grep: RegExp | RegExp[];
  grepInvert: RegExp | RegExp[] | null;
  metadata: Record<string, unknown>;
  name: string;
  outputDir: string;
  repeatEach: number;
  retries: number;
  snapshotDir: string;
  teardown?: string;
  testDir: string;
  testIgnore: string | RegExp | Array<string | RegExp>;
  testMatch: string | RegExp | Array<string | RegExp>;
  timeout: number;
  use: PlayRightUseOptions;
}

export interface Suite {
  allTests(): TestCase[];
  entries(): Array<Suite | TestCase>;
  location?: Location;
  parent?: Suite;
  project(): FullProject | undefined;
  suites: Suite[];
  tests: TestCase[];
  title: string;
  titlePath(): string[];
  type: 'root' | 'project' | 'file' | 'describe';
}

export interface FullConfig
  extends Omit<
    PlayRightConfig,
    | 'forbidOnly'
    | 'fullyParallel'
    | 'globalSetup'
    | 'globalTeardown'
    | 'globalTimeout'
    | 'grep'
    | 'grepInvert'
    | 'maxFailures'
    | 'metadata'
    | 'preserveOutput'
    | 'projects'
    | 'reportSlowTests'
    | 'shard'
    | 'webServer'
    | 'workers'
  > {
  configFile?: string;
  forbidOnly: boolean;
  fullyParallel: boolean;
  globalSetup: string | null;
  globalTeardown: string | null;
  globalTimeout: number;
  grep: RegExp | RegExp[];
  grepInvert: RegExp | RegExp[] | null;
  maxFailures: number;
  metadata: Record<string, unknown>;
  preserveOutput: 'always' | 'never' | 'failures-only';
  projects: FullProject[];
  quiet: boolean;
  reportSlowTests: { max: number; threshold: number } | null;
  rootDir: string;
  shard: { current: number; total: number } | null;
  updateSnapshots: 'all' | 'changed' | 'missing' | 'none';
  version: string;
  webServer: PlayRightWebServer | null;
  workers: number;
}

export interface FullResult {
  status: 'passed' | 'failed' | 'timedout' | 'interrupted';
  startTime: Date;
  duration: number;
}

export interface Reporter {
  onBegin?(config: FullConfig, suite: Suite): void;
  onTestBegin?(test: TestCase, result: TestResult): void;
  onStdOut?(chunk: string | BinaryBuffer, test: void | TestCase, result: void | TestResult): void;
  onStdErr?(chunk: string | BinaryBuffer, test: void | TestCase, result: void | TestResult): void;
  onTestEnd?(test: TestCase, result: TestResult): void;
  onStepBegin?(test: TestCase, result: TestResult, step: TestStep): void;
  onStepEnd?(test: TestCase, result: TestResult, step: TestStep): void;
  onError?(error: TestError): void;
  onEnd?(
    result: FullResult
  ):
    | Promise<{ status?: FullResult['status'] } | undefined | void>
    | { status?: FullResult['status'] }
    | undefined
    | void;
  onExit?(): Promise<void> | void;
  printsToStdio?(): boolean;
}
