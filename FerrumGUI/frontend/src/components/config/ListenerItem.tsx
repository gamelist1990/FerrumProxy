import React, { useState } from 'react';
import { ArrowRight, Network } from 'lucide-react';
import { Card } from '../ui/Card';
import { Input } from '../ui/Input';
import { Switch } from '../ui/Switch';
import { Button } from '../ui/Button';
import {
  provisionListenerLetsEncrypt,
  uploadListenerTlsAssets,
  type ListenerConfig,
} from '../../api';
import { t } from '../../lang';
import { MappingIdentity } from './MappingIdentity';
import { mappingIdentity, withMappingIdentity } from './listenerRoutes';

interface ListenerItemProps {
  instanceId: string;
  index: number;
  listener: ListenerConfig;
  onChange: <K extends keyof ListenerConfig>(field: K, value: ListenerConfig[K]) => void;
  onTargetsChange: (targets: NonNullable<ListenerConfig['targets']>) => void;
  onHttpMappingsChange: (mappings: NonNullable<ListenerConfig['httpMappings']>) => void;
  onRemove?: () => void;
}

const createEmptyTarget = () => ({
  host: '',
  tcp: undefined,
  udp: undefined,
});

const createEmptyHttpMapping = () => ({
  path: '/',
  hostname: '',
  target: {
    host: '',
    tcp: undefined,
    udp: undefined,
  },
  targets: [{
    host: '',
    tcp: undefined,
    udp: undefined,
  }],
});

const parseOptionalPort = (value: string): number | undefined => {
  if (value.trim() === '') {
    return undefined;
  }
  const parsed = parseInt(value, 10);
  return Number.isNaN(parsed) ? undefined : parsed;
};

const DEFAULT_TARGET_PORT = 19132;

type TargetProtocol = 'both' | 'tcp' | 'udp';

const hasPort = (value: number | undefined | null): value is number =>
  value !== undefined && value !== null;

const getTargetProtocol = (target: { tcp?: number; udp?: number }): TargetProtocol => {
  const tcp = hasPort(target.tcp);
  const udp = hasPort(target.udp);
  if (tcp && !udp) return 'tcp';
  if (udp && !tcp) return 'udp';
  return 'both';
};

export const ListenerItem: React.FC<ListenerItemProps> = ({
  instanceId,
  index,
  listener,
  onChange,
  onTargetsChange,
  onHttpMappingsChange,
  onRemove,
}) => {
  const [certFile, setCertFile] = useState<File | null>(null);
  const [keyFile, setKeyFile] = useState<File | null>(null);
  const [provisioningCertificate, setProvisioningCertificate] = useState(false);
  const [certificateFeedback, setCertificateFeedback] = useState<{error: boolean; message: string} | null>(null);

  const targets = listener.targets !== undefined
    ? listener.targets
    : listener.target
      ? [listener.target]
      : [];
  const httpMappings = listener.httpMappings ?? [];
  const hasHttpMappings = httpMappings.length > 0;
  const hasClientIdentity = httpMappings.some(mapping => mappingIdentity(mapping) !== 'inherit');
  const tcpEnabled = hasPort(listener.tcp);
  const udpEnabled = hasPort(listener.udp);

  const handleTargetChange = (targetIndex: number, field: 'host' | 'tcp' | 'udp', value: string | number | undefined) => {
    const nextTargets = targets.map((target, currentIndex) => (
      currentIndex === targetIndex ? { ...target, [field]: value } : target
    ));
    onTargetsChange(nextTargets);
  };

  const handleTargetProtocolChange = (targetIndex: number, protocol: TargetProtocol) => {
    const nextTargets = targets.map((target, currentIndex) => {
      if (currentIndex !== targetIndex) {
        return target;
      }
      let tcp = target.tcp;
      let udp = target.udp;
      if (protocol === 'tcp') {
        tcp = hasPort(tcp) ? tcp : DEFAULT_TARGET_PORT;
        udp = undefined;
      } else if (protocol === 'udp') {
        udp = hasPort(udp) ? udp : DEFAULT_TARGET_PORT;
        tcp = undefined;
      } else {
        tcp = hasPort(tcp) ? tcp : (hasPort(udp) ? udp : DEFAULT_TARGET_PORT);
        udp = hasPort(udp) ? udp : (hasPort(target.tcp) ? target.tcp : DEFAULT_TARGET_PORT);
      }
      return { ...target, tcp, udp };
    });
    onTargetsChange(nextTargets);
  };

  const addTarget = () => {
    onTargetsChange([...targets, { ...createEmptyTarget(), host: targets[0]?.host ?? '' }]);
  };

  const removeTarget = (targetIndex: number) => {
    const nextTargets = targets.filter((_, currentIndex) => currentIndex !== targetIndex);
    onTargetsChange(nextTargets);
  };

  const addHttpMapping = () => {
    onHttpMappingsChange([...httpMappings, createEmptyHttpMapping()]);
  };

  const updateHttpMapping = (
    mappingIndex: number,
    field: 'path' | 'hostname' | 'host' | 'tcp',
    value: string | number | undefined,
  ) => {
    const nextMappings = httpMappings.map((mapping, currentIndex) => {
      if (currentIndex !== mappingIndex) {
        return mapping;
      }

      const target = mapping.targets?.[0] ?? mapping.target ?? createEmptyTarget();
      if (field === 'hostname') return { ...mapping, hostname: String(value ?? '').trim().toLowerCase() || undefined };
      if (field === 'path') {
        return { ...mapping, path: String(value ?? '/') };
      }
      const nextTarget = { ...target, [field]: value };
      return { ...mapping, target: nextTarget, targets: [nextTarget, ...(mapping.targets?.slice(1) ?? [])] };
    });
    onHttpMappingsChange(nextMappings);
  };

  const removeHttpMapping = (mappingIndex: number) => {
    onHttpMappingsChange(httpMappings.filter((_, currentIndex) => currentIndex !== mappingIndex));
  };

  const handleTlsBundleUpload = async () => {
    if (!certFile || !keyFile) {
      alert(t('selectCertAndKey') || 'Select both certificate and key files.');
      return;
    }

    try {
      const [certPem, keyPem] = await Promise.all([certFile.text(), keyFile.text()]);
      const uploaded = await uploadListenerTlsAssets(instanceId, index, { certPem, keyPem });

      onChange('https', {
        ...listener.https,
        enabled: true,
        certPath: uploaded.certPath,
        keyPath: uploaded.keyPath,
      });

      setCertFile(null);
      setKeyFile(null);
      alert(t('tlsUploadSuccess') || 'TLS files uploaded successfully.');
    } catch (error: unknown) {
      const message = error instanceof Error ? error.message : String(error);
      alert(`${t('tlsUploadFailed') || 'Failed to upload TLS files:'} ${message}`);
    }
  };

  const configuredDomains = listener.https?.letsEncryptDomains?.length
    ? listener.https.letsEncryptDomains
    : listener.https?.letsEncryptDomain
      ? [listener.https.letsEncryptDomain]
      : [];

  const handleLetsEncryptProvision = async () => {
    const domains = Array.from(new Set(
      configuredDomains
        .map((domain) => domain.trim().toLowerCase())
        .filter(Boolean)
    ));

    if (domains.length === 0) {
      setCertificateFeedback({error:true,message:t('letsEncryptDomainRequired') || 'Enter at least one domain.'});
      return;
    }

    setCertificateFeedback(null);
    setProvisioningCertificate(true);
    try {
      const result = await provisionListenerLetsEncrypt(instanceId, index, {
        domains,
        email: listener.https?.letsEncryptEmail,
      });
      onChange('https', {
        ...listener.https,
        enabled: true,
        autoDetect: true,
        autoProvision: true,
        letsEncryptDomain: result.domains[0],
        letsEncryptDomains: result.domains,
        certPath: result.certPath,
        keyPath: result.keyPath,
      });
      setCertificateFeedback({ error: false, message: result.alreadyPresent
          ? (t('letsEncryptAlreadyPresent') || 'Certificate already exists.')
          : (t('letsEncryptProvisionSuccess') || 'Certificate issued successfully.') });
    } catch (error: unknown) {
      const message = error instanceof Error ? error.message : String(error);
      setCertificateFeedback({error:true,message:`${t('letsEncryptProvisionFailed') || 'Certificate issuance failed:'} ${message}`});
    } finally {
      setProvisioningCertificate(false);
    }
  };

  return (
    <Card
      className="listener-route-card"
      title={<span className="route-card-title"><Network size={16} />{t('routeTitle')} #{index + 1}</span>}
      actions={
        onRemove ? (
          <Button variant="danger" onClick={onRemove} style={{ padding: '0.4rem 0.8rem', fontSize: '0.8rem' }}>
            {t('delete') || 'Delete'}
          </Button>
        ) : undefined
      }
    >
      <div className="route-flow" aria-label={t('routeSummary')}>
        <div><small>{t('publicEndpoint')}</small><code>{listener.bind || '0.0.0.0'}</code><span>TCP {listener.tcp ?? '—'} · UDP {listener.udp ?? '—'}</span></div>
        <ArrowRight size={20} aria-hidden="true" />
        <div><small>{t('forwardDestination')}</small><code>{targets[0]?.host || '—'}</code><span>TCP {targets[0]?.tcp ?? '—'} · UDP {targets[0]?.udp ?? '—'}</span></div>
      </div>
      <h5 className="route-section-title">{t('publicEndpoint')}</h5>
      <div className="ui-grid route-endpoint-grid">
        <Input
          label={t('bindAddress') || 'Bind Address'}
          value={listener.bind || ''}
          onChange={(e) => onChange('bind', e.target.value)}
          placeholder="0.0.0.0"
        />
        <div>
          <Switch
            label={t('enableTcpListener') || 'Enable TCP'}
            checked={tcpEnabled}
            onChange={(checked) => onChange('tcp', checked ? (listener.tcp ?? 25565) : undefined)}
          />
          {tcpEnabled && (
            <Input
              label={t('publicTcpPort')}
              type="number"
                  min={1} max={65535} step={1}
              value={listener.tcp || ''}
              onChange={(e) => onChange('tcp', parseOptionalPort(e.target.value))}
            />
          )}
        </div>
        <div>
          <Switch
            label={t('enableUdpListener') || 'Enable UDP'}
            checked={udpEnabled}
            onChange={(checked) => onChange('udp', checked ? (listener.udp ?? 25565) : undefined)}
          />
          {udpEnabled && (
            <Input
              label={t('publicUdpPort')}
              type="number"
                  min={1} max={65535} step={1}
              value={listener.udp || ''}
              onChange={(e) => onChange('udp', parseOptionalPort(e.target.value))}
            />
          )}
        </div>
      </div>
      {!tcpEnabled && !udpEnabled && (
        <p className="text-sm text-secondary mb-4" style={{ color: 'var(--color-danger, #e5534b)' }}>
          {t('protocolBothDisabled') || 'Both TCP and UDP are disabled. This listener will not accept any traffic.'}
        </p>
      )}

      <div className="mt-4 mb-4">
        <Switch
          label={t('nethernetTransport')}
          checked={listener.bedrockTransport === 'nethernet'}
          disabled={hasClientIdentity && listener.bedrockTransport !== 'nethernet'}
          onChange={(checked) => onChange('bedrockTransport', checked ? 'nethernet' : 'raknet')}
        />
        {listener.bedrockTransport === 'nethernet' && (
          <div className="space-y-3">
            <Switch label={t('netherDiagnosticsToggle')} checked={listener.nethernetDiagnostics || false}
              onChange={(checked) => onChange('nethernetDiagnostics', checked)} />
            <p className="text-sm text-secondary">{t('netherDiagnosticsHint')}</p>
            <p className="text-sm text-secondary">{t('nethernetTransportHint')}</p>
            <div className="grid grid-cols-1 md:grid-cols-2 gap-4">
              <Input label={t('nethernetAdvertiseHost')} placeholder="132.145.118.98"
                value={listener.nethernetAdvertiseHost || ''}
                onChange={(e) => {
                  onChange('nethernetAdvertiseHost', e.target.value.trim() || undefined);
                }} />
              <Input label={t('nethernetAdvertisePort')} type="number" min={1} max={65535} step={1}
                placeholder={String(listener.udp || 19132)} value={listener.nethernetAdvertisePort || ''}
                disabled={!listener.nethernetAdvertiseHost}
                onChange={(e) => onChange('nethernetAdvertisePort', parseOptionalPort(e.target.value))} />
            </div>
            <p className="text-sm text-secondary">{t('nethernetAdvertiseHint')}</p>
          </div>
        )}
      </div>

      <div className="mt-4 mb-4">
        <Switch
          label="HAProxy Protocol"
          checked={listener.haproxy || false}
          disabled={hasClientIdentity && !listener.haproxy}
          onChange={(checked) => onChange('haproxy', checked)}
        />
        {hasClientIdentity && <p className="ui-help-text">{t('identityListenerHint')}</p>}
      </div>

      {listener.bedrockTransport !== 'nethernet' && <div className="mt-4 mb-4">
        <Switch
          label={t('rewriteBedrockPongPorts') || 'Rewrite Bedrock pong ports'}
          checked={listener.rewriteBedrockPongPorts ?? true}
          onChange={(checked) => onChange('rewriteBedrockPongPorts', checked)}
        />
      </div>}

      <div className="mt-4 mb-4">
        <Switch
          label={t('enableHttpsListener') || 'Enable HTTPS Listener'}
          checked={listener.https?.enabled || false}
          onChange={(checked) => onChange('https', {
            enabled: checked,
            http3: checked && (listener.https?.http3 ?? false),
            autoDetect: listener.https?.autoDetect ?? true,
            autoProvision: listener.https?.autoProvision ?? false,
            letsEncryptDomain: listener.https?.letsEncryptDomain || 'play.pexserver.com',
            letsEncryptDomains: listener.https?.letsEncryptDomains || ['play.pexserver.com'],
            letsEncryptEmail: listener.https?.letsEncryptEmail || '',
            certPath: listener.https?.certPath || '',
            keyPath: listener.https?.keyPath || '',
          })}
        />
      </div>

      {listener.https?.enabled && (
        <>
          <Switch label="HTTP/3 (QUIC / UDP)" checked={listener.https?.http3 ?? false} onChange={checked => onChange('https', { ...listener.https, enabled: true, http3: checked })} />
          <p className="text-xs text-slate-400">HTTP/3 uses UDP at the HTTPS TCP port. Keep TCP enabled for wget and WebSocket uploads. Explicit hostname routes are required.</p>
          <div className="ui-grid">
            <Switch
              label={t('autoDetectLetsEncrypt') || 'Auto-detect Let\'s Encrypt'}
              checked={listener.https?.autoDetect ?? true}
              onChange={(checked) => onChange('https', {
                ...listener.https,
                enabled: true,
                autoDetect: checked,
              })}
            />
            <Input
              label={t('letsEncryptDomains') || 'Let\'s Encrypt Domains'}
              value={configuredDomains.join(', ')}
              onChange={(e) => onChange('https', {
                ...listener.https,
                enabled: true,
                letsEncryptDomain: e.target.value.split(',')[0]?.trim() || '',
                letsEncryptDomains: e.target.value
                  .split(',')
                  .map((domain) => domain.trim()),
              })}
              placeholder="play.pexserver.com, api.pexserver.com"
            />
            <Input
              label={t('letsEncryptEmail') || 'Let\'s Encrypt Email'}
              type="email"
              value={listener.https?.letsEncryptEmail || ''}
              onChange={(e) => onChange('https', {
                ...listener.https,
                enabled: true,
                letsEncryptEmail: e.target.value,
              })}
              placeholder="admin@example.com"
            />
          </div>

          <div className="mt-4 mb-4">
            <Switch
              label={t('autoProvisionLetsEncrypt') || 'Automatically issue missing certificate'}
              checked={listener.https?.autoProvision ?? false}
              onChange={(checked) => onChange('https', {
                ...listener.https,
                enabled: true,
                autoDetect: true,
                autoProvision: checked,
              })}
            />
            <Button
              variant="secondary"
              disabled={provisioningCertificate}
              onClick={() => { void handleLetsEncryptProvision(); }}
            >
              {provisioningCertificate
                ? (t('letsEncryptProvisioning') || 'Checking...')
                : (t('checkAndProvisionLetsEncrypt') || 'Check and issue certificate')}
            </Button>
            {certificateFeedback && <p role={certificateFeedback.error ? 'alert' : 'status'} className="ui-help-text">{certificateFeedback.message}</p>}
            <p className="ui-help-text">
              {t('letsEncryptProvisionHint') || 'All comma-separated domains are included in one SAN certificate for the same IP address.'}
            </p>
          </div>

          <div className="ui-grid">
            <Input
              label={t('tlsCertPath') || 'TLS Certificate Path'}
              value={listener.https?.certPath || ''}
              onChange={(e) => onChange('https', {
                ...listener.https,
                enabled: true,
                certPath: e.target.value,
              })}
              placeholder="/etc/letsencrypt/live/example.com/fullchain.pem"
            />
            <Input
              label={t('tlsKeyPath') || 'TLS Private Key Path'}
              value={listener.https?.keyPath || ''}
              onChange={(e) => onChange('https', {
                ...listener.https,
                enabled: true,
                keyPath: e.target.value,
              })}
              placeholder="/etc/letsencrypt/live/example.com/privkey.pem"
            />
          </div>

          <div className="ui-divider">
            <span className="ui-divider-label">{t('tlsUploadSection') || 'TLS Upload'}</span>
          </div>

          <div className="ui-grid">
            <Input
              label={t('tlsCertFile') || 'Certificate PEM'}
              type="file"
              accept=".pem,.crt,.cer"
              onChange={(e) => {
                setCertFile(e.target.files?.[0] ?? null);
              }}
            />
            <Input
              label={t('tlsKeyFile') || 'Private Key PEM'}
              type="file"
              accept=".pem,.key"
              onChange={(e) => {
                setKeyFile(e.target.files?.[0] ?? null);
              }}
            />
          </div>

          <Button variant="secondary" onClick={() => { void handleTlsBundleUpload(); }}>
            {t('uploadTlsFiles') || 'Upload TLS Files'}
          </Button>

          <p className="ui-help-text">
            {t('tlsUploadHint') || 'Uploading PEM files stores them inside this instance and fills the cert/key paths automatically.'}
          </p>
        </>
      )}

      <Input
        label="Webhook URL"
        value={listener.webhook || ''}
        onChange={(e) => onChange('webhook', e.target.value)}
        placeholder="https://discord.com/api/webhooks/..."
        fullWidth
      />

      <div className="ui-divider">
        <span className="ui-divider-label">{t('targetServers') || 'Target Servers'}</span>
      </div>

      <p className="text-sm text-secondary mb-4">
        {hasHttpMappings
          ? httpMappings.some(mapping => mapping.sendProxyV2) ? t('identityNoFallback') : (t('optionalFallbackTargets') || 'With HTTP mappings, standard targets are optional fallbacks for unmatched or non-HTTP TCP traffic.')
          : (t('fallbackOrder') || 'Targets are tried in order. If the first target fails, the next target is used.')}
      </p>

      <p className="text-sm text-secondary mb-4">
        {t('splitTargetHint') || 'To route TCP and UDP to different hosts, add a "TCP only" target and a "UDP only" target with separate hosts.'}
      </p>

      {targets.length === 0 && (
        <p className="text-sm text-secondary mb-4">
          {t('noFallbackTargets') || 'No fallback target is configured. HTTP/HTTPS traffic will use the path mappings below.'}
        </p>
      )}

      {targets.map((target, targetIndex) => {
        const protocol = getTargetProtocol(target);
        const protocolOptions: Array<{ value: TargetProtocol; label: string }> = [
          { value: 'both', label: t('protoBoth') || 'TCP + UDP' },
          { value: 'tcp', label: t('protoTcpOnly') || 'TCP only' },
          { value: 'udp', label: t('protoUdpOnly') || 'UDP only' },
        ];
        return (
          <div key={targetIndex} className="route-target">
            <div className="flex justify-between items-center mb-2">
              <strong className="text-primary">
                {(t('targetServer') || 'Target Server')} #{targetIndex + 1}
              </strong>
              {(targets.length > 1 || hasHttpMappings) && (
                <Button
                  variant="danger"
                  onClick={() => removeTarget(targetIndex)}
                  style={{ padding: '0.3rem 0.7rem', fontSize: '0.8rem' }}
                >
                  {t('removeTargetServer') || 'Remove Target'}
                </Button>
              )}
            </div>

            <div className="mb-2">
              <label className="ui-label" style={{ display: 'block', marginBottom: '0.35rem' }}>
                {t('protocolScope') || 'Protocol'}
              </label>
              <div className="route-protocol-options">
                {protocolOptions.map((option) => (
                  <Button
                    key={option.value}
                    aria-pressed={protocol === option.value}
                    variant={protocol === option.value ? 'primary' : 'ghost'}
                    onClick={() => handleTargetProtocolChange(targetIndex, option.value)}
                    style={{ padding: '0.35rem 0.85rem', fontSize: '0.8rem' }}
                  >
                    {option.label}
                  </Button>
                ))}
              </div>
            </div>

            <div className="ui-grid">
              <Input
                label={t('targetHost') || 'Target Host'}
                value={target.host || ''}
                onChange={(e) => handleTargetChange(targetIndex, 'host', e.target.value)}
                placeholder="localhost"
              />
              {protocol !== 'udp' && (
                <Input
                  label={t('targetTcpPort')}
                  type="number"
                  min={1} max={65535} step={1}
                  value={target.tcp || ''}
                  onChange={(e) => handleTargetChange(targetIndex, 'tcp', parseOptionalPort(e.target.value))}
                />
              )}
              {protocol !== 'tcp' && (
                <Input
                  label={t('targetUdpPort')}
                  type="number"
                  min={1} max={65535} step={1}
                  value={target.udp || ''}
                  onChange={(e) => handleTargetChange(targetIndex, 'udp', parseOptionalPort(e.target.value))}
                />
              )}
            </div>
          </div>
        );
      })}

      <Button variant="ghost" onClick={addTarget}>
        + {t('addTargetServer') || 'Add Target Server'}
      </Button>

      {(listener.tcp || listener.https?.enabled || hasHttpMappings) && (
        <>
          <details className="route-http-details" open={hasHttpMappings || undefined}>
          <summary>{t('httpPathMappings')} <span className="route-count">{httpMappings.length}</span></summary>

          <p className="text-sm text-secondary mb-4">
            {t('httpPathMappingsHint') || 'For HTTP/HTTPS traffic, the longest matching path is routed first. Choose paths carefully when they overlap.'}
          </p>

          {httpMappings.map((mapping, mappingIndex) => {
            const target = mapping.targets?.[0] ?? mapping.target ?? createEmptyTarget();
            const identity = mappingIdentity(mapping);
            const protectedRoute = identity !== 'inherit';
            return (
              <div key={mappingIndex} className="mb-4">
                <div className="flex justify-between items-center mb-2">
                  <strong className="text-primary">
                    {(t('httpPathMapping') || 'HTTP Mapping')} #{mappingIndex + 1}
                  </strong>
                  <Button
                    variant="danger"
                    onClick={() => removeHttpMapping(mappingIndex)}
                    style={{ padding: '0.3rem 0.7rem', fontSize: '0.8rem' }}
                  >
                    {t('remove') || 'Remove'}
                  </Button>
                </div>

                <div className="ui-grid">
                  <Input
                    label={protectedRoute ? t('identityHostname') : t('routingHostname')}
                    value={mapping.hostname || ''}
                    onChange={(e) => updateHttpMapping(mappingIndex, 'hostname', e.target.value)}
                    placeholder="share.pexserver.com"
                  />
                  <Input
                    label={t('externalPath') || 'External Path'}
                    value={mapping.path || '/'}
                    onChange={(e) => updateHttpMapping(mappingIndex, 'path', e.target.value)}
                    placeholder="/"
                  />
                  <Input
                    label={protectedRoute ? t('identityTargetIp') : t('targetUrl')}
                    value={target.host || ''}
                    onChange={(e) => updateHttpMapping(mappingIndex, 'host', e.target.value)}
                    placeholder={protectedRoute ? '192.0.2.10' : 'https://example.com/base'}
                  />
                  <Input
                    label={t('targetTcpPort')}
                    type="number"
                  min={1} max={65535} step={1}
                    value={target.tcp || ''}
                    onChange={(e) => updateHttpMapping(mappingIndex, 'tcp', parseOptionalPort(e.target.value))}
                    placeholder={protectedRoute ? '8891' : 'auto'}
                  />
                </div>
                <MappingIdentity
                  value={identity}
                  blocked={!!listener.haproxy || listener.bedrockTransport === 'nethernet' || !tcpEnabled}
                  onChange={mode => onHttpMappingsChange(httpMappings.map((item, currentIndex) =>
                    currentIndex === mappingIndex ? withMappingIdentity(item, mode) : item
                  ))}
                />
              </div>
            );
          })}

          <Button variant="ghost" onClick={addHttpMapping}>
            + {t('addHttpPathMapping') || 'Add HTTP Mapping'}
          </Button>
          </details>
        </>
      )}
    </Card>
  );
};
