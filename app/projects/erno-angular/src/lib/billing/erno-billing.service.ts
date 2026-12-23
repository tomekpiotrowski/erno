import { Inject, Injectable } from '@angular/core';
import { HttpClient } from '@angular/common/http';
import { Observable } from 'rxjs';
import { ERNO_CONFIG, ErnoConfig } from '../erno.config';

@Injectable()
export class ErnoBillingService {
  constructor(
    @Inject(ERNO_CONFIG) private config: ErnoConfig,
    private http: HttpClient,
  ) {}

  getCheckoutUrl(plan: string): Observable<{ url: string }> {
    return this.http.post<{ url: string }>(`${this.config.baseUrl}/api/billing/checkout`, { plan });
  }

  getPortalUrl(): Observable<{ url: string }> {
    return this.http.post<{ url: string }>(`${this.config.baseUrl}/api/billing/portal`, {});
  }
}
