import { test, expect } from "@playwright/test";
class E extends Error { constructor(public readonly code: string) { super(code); } }
test("propriété de paramètre", () => { expect(new E("x").code).toBe("x"); });
