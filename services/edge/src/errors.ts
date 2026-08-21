/** Error bodies matching `services/api`'s `ApiError`: `{error, message}`. */

export class ApiError extends Error {
  constructor(readonly status: number, readonly code: string, message: string) {
    super(message);
  }
  static unauthorized = (m: string) => new ApiError(401, "unauthorized", m);
  static notFound = (m: string) => new ApiError(404, "not_found", m);
  static badRequest = (m: string) => new ApiError(400, "bad_request", m);
  static forbidden = (m: string) => new ApiError(403, "forbidden", m);
  static conflict = (m: string) => new ApiError(409, "conflict", m);
  static rateLimited = (m: string) => new ApiError(429, "rate_limited", m);

  response(): Response {
    return json({ error: this.code, message: this.message }, this.status);
  }
}

export function json(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), { status, headers: { "content-type": "application/json" } });
}
