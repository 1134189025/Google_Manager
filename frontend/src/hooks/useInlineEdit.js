import { useState, useRef, useEffect, useMemo } from 'react';
import { normalizePhoneNumber } from '../utils/phoneUtils';
import { extractPhoneAndSmsUrl, normalizeSmsUrlInput } from '../utils/smsUtils';
import {
    appendUniqueLine,
    isMultilineField,
    normalizeMultiValueValue,
} from '../utils/multiValueField';
import { confirmDialog, messageDialog } from '../utils/dialogs';

const focusEditableField = (element, multiline = false) => {
    // 编辑框可能已卸载（例如微任务执行前编辑被取消），此时无需聚焦
    if (!element) return;

    try {
        element.focus({ preventScroll: true });
    } catch {
        element.focus();
    }

    if (typeof element.setSelectionRange !== 'function') return;

    if (multiline) {
        const length = String(element.value || '').length;
        element.setSelectionRange(length, length);
        return;
    }

    element.select();
};

const useInlineEdit = ({
    onInlineEdit,
    onInlineEditMany,
    getAccount,
    allGroups,
    knownCategoryNames = null,
    recentValuesByField = {},
}) => {
    const effectiveKnownCategories = knownCategoryNames ?? allGroups ?? null;
    const [editingCell, setEditingCell] = useState(null);
    const [editValue, setEditValue] = useState('');
    const inputRef = useRef(null);
    const [showSuggestions, setShowSuggestions] = useState(false);
    const isSelectingSuggestionRef = useRef(false);
    const confirmingRef = useRef(false);
    // 每次打开或关闭编辑器都换新编号；保存结果只作用于发起它的那次编辑。
    const editSessionRef = useRef(0);
    const savingSessionRef = useRef(null);
    const isSavingCurrent = () => savingSessionRef.current === editSessionRef.current;

    const getSuggestionsForField = (field) => {
        if (!field) return [];
        const recent = recentValuesByField[field] || [];
        if (recent.length > 0) return recent.slice(0, 5);
        if (field === 'groupName' && Array.isArray(allGroups)) return allGroups.slice(0, 5);
        return [];
    };

    const activeField = editingCell?.field || 'groupName';
    const activeSuggestions = useMemo(
        () => getSuggestionsForField(activeField),
        [activeField, allGroups, recentValuesByField]
    );

    const filteredSuggestions = useMemo(() => {
        const keyword = String(editValue || '').trim().toLowerCase();
        if (!keyword) return activeSuggestions.slice(0, 5);
        return activeSuggestions
            .filter(item => item.toLowerCase().includes(keyword))
            .slice(0, 5);
    }, [activeSuggestions, editValue]);

    useEffect(() => {
        if (!editingCell || !inputRef.current) return;
        focusEditableField(inputRef.current, isMultilineField(editingCell.field));
    }, [editingCell]);

    useEffect(() => {
        if (!editingCell || !inputRef.current || !isMultilineField(editingCell.field)) return;
        const element = inputRef.current;
        element.style.height = 'auto';
        element.style.height = `${Math.min(Math.max(element.scrollHeight, 96), 260)}px`;
    }, [editingCell, editValue]);

    const handleCellClick = (value, label, copyToClipboard) => {
        if (value && !editingCell && typeof copyToClipboard === 'function') {
            copyToClipboard(value, label);
        }
    };

    const handleCellDoubleClick = (e, accountId, field, currentValue) => {
        e.stopPropagation();
        if (typeof e.preventDefault === 'function') {
            e.preventDefault();
        }
        const safeValue = currentValue || '';
        editSessionRef.current += 1;
        setEditingCell({ accountId, field, originalValue: safeValue });
        setEditValue(safeValue);
        setShowSuggestions(getSuggestionsForField(field).length > 0);
    };

    const cancelEdit = () => {
        editSessionRef.current += 1;
        setEditingCell(null);
        setEditValue('');
        setShowSuggestions(false);
        isSelectingSuggestionRef.current = false;
    };

    /**
     * 计算一次保存要提交的字段补丁
     * - phone / smsUrl 支持整串粘贴 `号码|接码地址`，一次提交两个字段，避免只存一半；
     * - 直接改手机号且已有接码地址时，提示会一并清除旧绑定，取消则放弃保存。
     */
    const buildSavePatch = (rawValueOverride) => {
        const field = editingCell.field;
        const rawInput = String(rawValueOverride ?? editValue ?? '');
        const originalValue = normalizeMultiValueValue(field, String(editingCell.originalValue ?? ''), effectiveKnownCategories);
        const patch = {};

        if (field === 'phone' || field === 'smsUrl') {
            const { phone, smsUrl } = extractPhoneAndSmsUrl(rawInput);
            const account = typeof getAccount === 'function' ? getAccount(editingCell.accountId) : null;
            const currentSmsUrl = normalizeSmsUrlInput(account?.smsUrl || '');

            if (field === 'phone') {
                // 删空即清除手机号；号码与接码地址是绑定关系，有接码地址时一并确认清除
                if (!rawInput.trim()) {
                    if (!editingCell.originalValue) return { patch: {} };
                    if (currentSmsUrl) {
                        return {
                            confirm: '清空手机号后，是否同时清除该账号的接码地址？',
                            patch: { phone: '', smsUrl: '' },
                        };
                    }
                    return { patch: { phone: '' } };
                }

                const nextPhone = phone || normalizePhoneNumber(rawInput);
                if (!nextPhone) return { error: '手机号无效，请检查后再保存' };

                const phoneChanged = normalizePhoneNumber(nextPhone) !== normalizePhoneNumber(editingCell.originalValue || '');
                if (phoneChanged && currentSmsUrl && !smsUrl) {
                    return {
                        confirm: '手机号已改变，是否同时清除该账号原来的接码地址？',
                        patch: { phone: normalizePhoneNumber(nextPhone), smsUrl: '' },
                    };
                }

                patch.phone = normalizePhoneNumber(nextPhone);
                if (smsUrl) patch.smsUrl = smsUrl;
                return { patch };
            }

            // smsUrl 字段：允许只填链接，也允许整串粘贴（同时更新手机号）
            const nextSmsUrl = smsUrl || normalizeSmsUrlInput(rawInput);
            if (rawInput.trim() && !nextSmsUrl) {
                return { error: '接码地址必须是 https 链接，例如 https://sms6688.com/api/sms/recordText?token=...' };
            }
            patch.smsUrl = nextSmsUrl;
            if (phone && normalizePhoneNumber(phone) !== normalizePhoneNumber(account?.phone || '')) {
                patch.phone = normalizePhoneNumber(phone);
            }
            return { patch };
        }

        let currentValue = rawInput;
        if (isMultilineField(field)) {
            currentValue = normalizeMultiValueValue(field, currentValue, effectiveKnownCategories);
        }
        if (originalValue !== currentValue || field === 'smsUrl') {
            patch[field] = currentValue;
        }
        return { patch };
    };

    const commitPatch = (accountId, patch) => {
        const keys = Object.keys(patch);
        if (typeof onInlineEditMany === 'function' && keys.length > 1) {
            return onInlineEditMany(accountId, patch);
        }
        if (!onInlineEdit) return undefined;
        if (keys.length === 1) return onInlineEdit(accountId, keys[0], patch[keys[0]]);
        // 没有批量回调时退化为逐字段提交；同一账号保存中会拒绝并发写入，须依次等待
        return (async () => {
            for (const key of keys) {
                if (await onInlineEdit(accountId, key, patch[key]) === false) return false;
            }
            return true;
        })();
    };

    const submitPatch = (accountId, patch) => {
        const session = editSessionRef.current;
        const settle = (result) => {
            if (savingSessionRef.current === session) savingSessionRef.current = null;
            if (editSessionRef.current !== session) return;
            if (result !== false) {
                cancelEdit();
                return;
            }
            // 用户已把焦点移到别处（如搜索框）时不抢回
            const active = document.activeElement;
            if (!active || active === document.body) inputRef.current?.focus();
        };

        const pending = commitPatch(accountId, patch);
        if (typeof pending?.then !== 'function') {
            settle(pending);
            return undefined;
        }
        savingSessionRef.current = session;
        return pending.then(settle, (error) => {
            console.error('行内保存失败:', error);
            settle(false);
        });
    };

    const saveEdit = (rawValueOverride) => {
        // 确认框弹出时输入框会失焦，再次触发的保存直接忽略
        if (confirmingRef.current || isSavingCurrent()) return undefined;
        if (!editingCell) {
            cancelEdit();
            return undefined;
        }

        const { accountId } = editingCell;
        const { patch, error, confirm } = buildSavePatch(rawValueOverride);
        if (confirm) {
            // 例如「同时清除旧接码地址」：取消则放弃本次保存
            confirmingRef.current = true;
            return (async () => {
                let confirmed = false;
                try {
                    confirmed = await confirmDialog(confirm);
                } finally {
                    confirmingRef.current = false;
                }
                if (confirmed) await submitPatch(accountId, patch);
                else cancelEdit();
            })();
        }
        if (error) {
            confirmingRef.current = true;
            return (async () => {
                try {
                    await messageDialog(error, { title: '格式有误', kind: 'warning' });
                } finally {
                    confirmingRef.current = false;
                    queueMicrotask(() => {
                        inputRef.current?.focus();
                    });
                }
            })();
        }
        if (!patch || Object.keys(patch).length === 0) {
            cancelEdit();
            return undefined;
        }

        return submitPatch(accountId, patch);
    };

    const handleEditableInputBlur = () => {
        if (!isSelectingSuggestionRef.current) {
            saveEdit();
        } else {
            isSelectingSuggestionRef.current = false;
        }
    };

    const handleKeyDown = (e) => {
        if (!editingCell) return;

        const multiline = isMultilineField(editingCell.field);
        if (e.key === 'Escape') {
            if (typeof e.preventDefault === 'function') e.preventDefault();
            cancelEdit();
            return;
        }

        if (multiline) {
            if (e.key === 'Enter' && (e.ctrlKey || e.metaKey)) {
                if (typeof e.preventDefault === 'function') e.preventDefault();
                saveEdit();
            }
            return;
        }

        if (e.key === 'Enter') {
            if (typeof e.preventDefault === 'function') e.preventDefault();
            saveEdit();
        }
    };

    const selectSuggestion = (value) => {
        if (confirmingRef.current || isSavingCurrent()) return;
        isSelectingSuggestionRef.current = true;

        if (!editingCell) {
            cancelEdit();
            return;
        }

        if (isMultilineField(editingCell.field)) {
            setEditValue(prev => appendUniqueLine(editingCell.field, prev, value, effectiveKnownCategories));
            setShowSuggestions(getSuggestionsForField(editingCell.field).length > 0);
            queueMicrotask(() => {
                focusEditableField(inputRef.current, true);
            });
            isSelectingSuggestionRef.current = false;
            return;
        }

        setEditValue(value);
        isSelectingSuggestionRef.current = false;
        // 单选建议：也要走补丁逻辑（如 phone/smsUrl 需要拆分与校验）
        if (editingCell.field === 'phone' || editingCell.field === 'smsUrl') {
            saveEdit(value);
        } else {
            submitPatch(editingCell.accountId, { [editingCell.field]: value });
        }
    };

    // 保存期间的输入不会被提交，成功后还会随编辑器关闭而丢失，因此不接受
    const updateEditValue = (value) => {
        if (!isSavingCurrent()) setEditValue(value);
    };

    return {
        editingCell,
        editValue,
        setEditValue: updateEditValue,
        inputRef,
        showSuggestions,
        filteredSuggestions,
        handleCellClick,
        handleCellDoubleClick,
        handleEditableInputBlur,
        handleKeyDown,
        selectSuggestion,
        cancelEdit,
        buildSavePatch,
        isMultilineEditing: isMultilineField(editingCell?.field),
    };
};

export default useInlineEdit;
