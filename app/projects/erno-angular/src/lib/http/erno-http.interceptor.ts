import { inject, Injectable, Injector, runInInjectionContext } from '@angular/core';
import {
  HttpErrorResponse,
  HttpEvent,
  HttpHandler,
  HttpHandlerFn,
  HttpInterceptor,
  HttpInterceptorFn,
  HttpRequest,
} from '@angular/common/http';
import { Observable, throwError } from 'rxjs';
import { catchError, switchMap } from 'rxjs/operators';
import { ErnoAuthService, ernoAccessToken, isFatalRefreshError } from '../auth/erno-auth.service';
import { ERNO_CONFIG } from '../erno.config';

/**
 * Endpoints that the 401 recovery path calls itself. A 401 from one of these is
 * the recovery failing, not a request needing recovery — feeding it back into
 * `handle401` would refresh, log out, and refresh again without end.
 */
function isAuthRecovery(url: string): boolean {
  return url.includes('/api/auth/refresh') || url.includes('/api/auth/logout');
}

/**
 * The error-reporting ingest endpoint.
 *
 * A 401 from here must never start the refresh/logout dance: a failing refresh
 * throws, the global ErrorHandler reports it, and that report POSTs here again.
 * It also uses its own bearer ingest token, so the user JWT must never clobber it.
 */
function isErrorIngest(url: string): boolean {
  return url.includes('/api/otlp/v1/logs') || url.includes('/api/errors');
}

/**
 * True only when `reqUrl` targets the configured API origin (and optional path
 * prefix). Avoids string-prefix pitfalls where `https://api.example.com.evil.com`
 * would match `https://api.example.com` or `baseUrl = ''` would match every URL.
 */
function matchesApiOrigin(reqUrl: string, baseUrl: string): boolean {
  const trimmedBase = baseUrl.trim();
  if (!trimmedBase) {
    // Same-origin relative path (never protocol-relative `//other-host/...`).
    if (reqUrl.startsWith('/') && !reqUrl.startsWith('//')) {
      return true;
    }
    if (typeof window !== 'undefined' && window.location?.origin) {
      try {
        return new URL(reqUrl).origin === window.location.origin;
      } catch {
        return false;
      }
    }
    return false;
  }

  try {
    const fallbackOrigin =
      typeof window !== 'undefined' && window.location?.origin
        ? window.location.origin
        : 'http://localhost';
    const base = new URL(trimmedBase, fallbackOrigin);
    const target = new URL(reqUrl, fallbackOrigin);
    if (target.origin !== base.origin) {
      return false;
    }
    const basePath = base.pathname.replace(/\/+$/, '');
    if (!basePath) {
      return true;
    }
    return target.pathname === basePath || target.pathname.startsWith(`${basePath}/`);
  } catch {
    return false;
  }
}

function addToken(req: HttpRequest<unknown>): HttpRequest<unknown> {
  const token = ernoAccessToken();
  return token ? req.clone({ setHeaders: { Authorization: `Bearer ${token}` } }) : req;
}

function handle401(
  req: HttpRequest<unknown>,
  next: HttpHandlerFn,
  auth: ErnoAuthService,
  originalError: HttpErrorResponse,
): Observable<HttpEvent<unknown>> {
  if (!auth.refreshToken) {
    return throwError(() => originalError);
  }

  // `ErnoAuthService.refresh()` already coalesces concurrent callers onto one
  // in-flight POST, so concurrent 401s share that request and then retry.
  return auth.refresh().pipe(
    switchMap(() => next(addToken(req))),
    catchError(err => {
      // Only a 401 from refresh means the token is dead. A restarting API
      // answers 404 (liveness-only boot server), 0, 502, 503 — wiping the
      // session on those is why a dev restart logged the user out.
      if (isFatalRefreshError(err)) {
        auth.logout().subscribe({ error: () => undefined });
      }
      return throwError(() => err);
    }),
  );
}

/**
 * Attaches the JWT access token to requests against `baseUrl` and retries once
 * after a silent refresh on 401.
 *
 * Functional (and token-read without constructing `ErnoAuthService`) so the
 * first HTTP call cannot hit
 * `HTTP_INTERCEPTORS → interceptor → ErnoAuthService → HttpClient → HTTP_INTERCEPTORS`.
 * That cycle shows up as NG0200 when `restoreSession()` refreshes from the
 * auth constructor, or on the first `login`/`register` that builds the chain.
 */
export const ernoHttpInterceptor: HttpInterceptorFn = (req, next) => {
  const config = inject(ERNO_CONFIG);
  const injector = inject(Injector);

  if (!matchesApiOrigin(req.url, config.baseUrl) || isErrorIngest(req.url)) {
    return next(req);
  }

  return next(addToken(req)).pipe(
    catchError(err => {
      if (
        err instanceof HttpErrorResponse &&
        err.status === 401 &&
        !isAuthRecovery(req.url)
      ) {
        // Look up auth only on the 401 path. `restoreSession()` posts /refresh
        // from the `ErnoAuthService` constructor, and that request is what
        // first builds this chain — injecting auth at the top of the function
        // would re-enter the still-hydrating service.
        return handle401(req, next, injector.get(ErnoAuthService), err);
      }
      return throwError(() => err);
    }),
  );
};

/** Class adapter for apps that still register `HTTP_INTERCEPTORS` by `useClass`. */
@Injectable()
export class ErnoHttpInterceptor implements HttpInterceptor {
  private readonly injector = inject(Injector);

  intercept(req: HttpRequest<unknown>, next: HttpHandler): Observable<HttpEvent<unknown>> {
    return runInInjectionContext(this.injector, () =>
      ernoHttpInterceptor(req, downstream => next.handle(downstream)),
    );
  }
}
