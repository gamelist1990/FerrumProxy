import { useId } from 'react';
import { t } from '../../lang';
import type { IdentityMode } from './listenerRoutes';

interface Props {
  value: IdentityMode | 'conflict';
  blocked: boolean;
  onChange: (mode: IdentityMode) => void;
}

export function MappingIdentity({ value, blocked, onChange }: Props) {
  const group = useId();
  const conflict = value === 'conflict' || (blocked && value !== 'inherit');
  return (
    <fieldset className="mapping-identity" aria-describedby={group + '-hint'}>
      <legend className="ui-label">{t('identityLabel')}</legend>
      <div className="identity-options">
        {(['inherit', 'sendProxyV2', 'overwriteXForwardedFor'] as const).map(mode => (
          <label key={mode}>
            <input type="radio" name={group} value={mode} checked={value === mode}
              disabled={blocked && mode !== 'inherit'} onChange={() => onChange(mode)} />
            <span>{mode === 'inherit' ? t('identityInherit') :
              mode === 'sendProxyV2' ? 'PROXY protocol v2' : t('identityXff')}</span>
          </label>
        ))}
      </div>
      <p className="ui-help-text" id={group + '-hint'}>
        {blocked ? t('identityBlocked') : value === 'sendProxyV2' ? t('identityV2Hint') :
          value === 'overwriteXForwardedFor' ? t('identityXffHint') : t('identityDefaultHint')}
      </p>
      {conflict ? <p className="route-warning" role="alert">{t('identityConflict')}</p> :
        value !== 'inherit' && <p className="route-warning" role="status">{t('identityCompatibility')}</p>}
    </fieldset>
  );
}
