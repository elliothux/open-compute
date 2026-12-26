/** Explicit tenant variables and product capabilities, never host service bindings. */
export type Environment = Record<string, unknown>;
export interface TenantConstructor {
  new (ctx: unknown, env: Environment): object;
  readonly prototype: object;
}
export interface TrackedContext<Context extends object = object> {
  readonly context: Context;
  tasks: Promise<unknown>[];
  readonly extendLifetime: (promise: Promise<unknown>) => void;
  readonly runScope?: <T>(fn: () => T) => T;
}
export type Callable = (this: unknown, ...args: unknown[]) => unknown;
