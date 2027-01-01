import type { LeaseScope, ModalityGrant } from './app-protocol'
import type { ComputerPillDock } from './computer'

export type ComputerPillLocale = 'en' | 'zh' | 'fr' | 'es' | 'ru' | 'ar'

export interface ComputerPillCopy {
  locale: ComputerPillLocale
  langTag: string
  dir: 'ltr' | 'rtl'
  running: string
  thinking: string
  working: string
  waitingApproval: string
  idleReady: string
  selectWindowTitle: string
  selectMultiple: string
  addWindow: string
  moreWindows: string
  scope: Record<LeaseScope, string>
  modality: Record<ModalityGrant, string>
  models: string
  connectingTo: (app: string) => string
  operatingApp: (app: string) => string
  observingLabel: string
  observingApp: (app: string) => string
  executingStep: string
  confirmTitle: string
  confirmExpired: string
  handoffTitle: string
  handoffSubtitle: (app: string) => string
  taskEndedTitle: string
  openAnda: string
  stop: string
  expand: string
  deny: string
  denyAndStop: string
  approveOnce: string
  approve: string
  alwaysAllow: string
  allow: string
  sessionsCount: (count: number) => string
  pendingCount: (count: number) => string
  answerInChat: string
  noActiveSessions: string
  expandDrawer: string
  collapseDrawer: string
  pinDrawer: string
  unpinDrawer: string
  snapToNotch: string
  detachToPill: string
  snappedToNotch: string
  detachedToPill: string
  refresh: string
  settings: string
  stopSession: string
  openSession: string
  voiceStart: string
  voiceStop: string
  voiceCancel: string
  voiceListening: string
  voiceProcessing: string
  voiceSpeaking: string
  voiceHandsFree: string
  voiceConfigure: string
  voiceUnavailable: string
  voiceFailed: string
  voiceOffline: string
  voiceShortcutTaken: (key: string) => string
  dragHandle: string
  movedLeft: string
  movedRight: string
  movedUp: string
  movedDown: string
  docked: Record<ComputerPillDock, string>
}

const COPY: Record<ComputerPillLocale, ComputerPillCopy> = {
  en: {
    locale: 'en',
    langTag: 'en',
    dir: 'ltr',
    running: 'Running',
    thinking: 'Thinking',
    working: 'Working',
    waitingApproval: 'Approval',
    idleReady: 'Ready',
    selectWindowTitle: 'Allow Anda to operate a window?',
    selectMultiple: 'Select multiple',
    addWindow: 'Choose another window',
    moreWindows: 'More windows',
    scope: {
      observe_only: 'View only',
      background_edit: 'Background control',
      interactive_input: 'Keyboard and pointer control'
    },
    modality: {
      ax_only: 'Accessibility only',
      ax_and_local_ocr: 'Accessibility and local OCR',
      ax_ocr_and_vision: 'Accessibility, local OCR and window images'
    },
    models: 'Models',
    connectingTo: (app) => `Connecting to ${app}`,
    operatingApp: (app) => `Operating ${app}`,
    observingLabel: 'Observing...',
    observingApp: (app) => `Observing ${app}`,
    executingStep: 'Executing step',
    confirmTitle: 'Confirm Computer Use Action',
    confirmExpired: 'Confirmation expired',
    handoffTitle: 'Over to you',
    handoffSubtitle: (app) => `Continue in ${app}`,
    taskEndedTitle: 'Task ended',
    openAnda: 'Open Anda',
    stop: 'Stop task',
    expand: 'Open Anda window',
    deny: 'Deny',
    denyAndStop: 'Deny & Stop',
    approveOnce: 'Approve Once',
    approve: 'Approve',
    alwaysAllow: 'Always allow',
    allow: 'Allow',
    sessionsCount: (n) => (n === 1 ? '1 session' : `${n} sessions`),
    pendingCount: (n) => (n === 1 ? '1 pending' : `${n} pending`),
    answerInChat: 'Reply in chat',
    noActiveSessions: 'No active sessions',
    expandDrawer: 'Show active sessions',
    collapseDrawer: 'Collapse',
    pinDrawer: 'Keep expanded',
    unpinDrawer: 'Unpin drawer',
    snapToNotch: 'Dock to top island',
    detachToPill: 'Detach as floating pill',
    snappedToNotch: 'Docked to top island',
    detachedToPill: 'Detached as floating pill',
    refresh: 'Refresh sessions',
    settings: 'Settings',
    stopSession: 'Stop session',
    openSession: 'Open conversation',
    voiceStart: 'Voice input',
    voiceStop: 'Finish speaking',
    voiceCancel: 'Cancel voice',
    voiceListening: 'Listening',
    voiceProcessing: 'Transcribing…',
    voiceSpeaking: 'Speaking',
    voiceHandsFree: 'Hands-free',
    voiceConfigure: 'Configure voice',
    voiceUnavailable: 'Voice transcription is not configured',
    voiceFailed: 'Voice input failed',
    voiceOffline: 'Anda is not connected',
    voiceShortcutTaken: (key) => `Another app already uses ${key}`,
    dragHandle: 'Move Anda bar. Drag to top edge for Dynamic Island or click to toggle sessions.',
    movedLeft: 'Status bar moved left',
    movedRight: 'Status bar moved right',
    movedUp: 'Status bar moved up',
    movedDown: 'Status bar moved down',
    docked: {
      'top-center': 'Status bar docked top center',
      'top-right': 'Status bar docked top right',
      'top-left': 'Status bar docked top left',
      'bottom-center': 'Status bar docked bottom center'
    }
  },
  zh: {
    locale: 'zh',
    langTag: 'zh-Hans',
    dir: 'ltr',
    running: '正在执行',
    thinking: '思考中',
    working: '执行中',
    waitingApproval: '待审批',
    idleReady: '就绪',
    selectWindowTitle: '选择要操作的窗口',
    selectMultiple: '多选窗口',
    addWindow: '再选一个窗口',
    moreWindows: '更多窗口',
    scope: {
      observe_only: '仅查看',
      background_edit: '后台操作',
      interactive_input: '键盘和鼠标操作'
    },
    modality: {
      ax_only: '仅辅助功能',
      ax_and_local_ocr: '辅助功能和本机文字识别',
      ax_ocr_and_vision: '辅助功能、本机文字识别和窗口截图'
    },
    models: '模型',
    connectingTo: (app) => `正在连接 ${app}`,
    operatingApp: (app) => `正在操作 ${app}`,
    observingLabel: '正在观察窗口',
    observingApp: (app) => `正在观察 ${app}`,
    executingStep: '正在执行操作',
    confirmTitle: '确认高危操作',
    confirmExpired: '确认已超时',
    handoffTitle: '需要你接手',
    handoffSubtitle: (app) => `请在 ${app} 中继续`,
    taskEndedTitle: '任务已结束',
    openAnda: '展开对话',
    stop: '停止执行',
    expand: '展开 Anda 窗口',
    deny: '拒绝',
    denyAndStop: '拒绝并停止',
    approveOnce: '批准一次',
    approve: '批准',
    alwaysAllow: '总是允许',
    allow: '允许',
    sessionsCount: (n) => `${n} 个会话`,
    pendingCount: (n) => `${n} 项待审批`,
    answerInChat: '前往对话回复',
    noActiveSessions: '暂无运行中的会话',
    expandDrawer: '展开运行中的会话',
    collapseDrawer: '收起',
    pinDrawer: '固定展开',
    unpinDrawer: '取消固定',
    snapToNotch: '吸附为顶部灵动岛',
    detachToPill: '脱离为悬浮胶囊',
    snappedToNotch: '已吸附为顶部灵动岛',
    detachedToPill: '已脱离为悬浮胶囊',
    refresh: '刷新会话',
    settings: '设置',
    stopSession: '停止会话',
    openSession: '打开对话',
    voiceStart: '语音对话',
    voiceStop: '说完发送',
    voiceCancel: '取消语音',
    voiceListening: '正在聆听',
    voiceProcessing: '正在识别…',
    voiceSpeaking: '正在播报',
    voiceHandsFree: '免提连麦',
    voiceConfigure: '配置语音服务',
    voiceUnavailable: '尚未配置语音识别服务',
    voiceFailed: '语音输入失败',
    voiceOffline: 'Anda 未连接',
    voiceShortcutTaken: (key) => `${key} 已被其他应用占用`,
    dragHandle: '拖动到顶部吸附为灵动岛，向下拖离变为悬浮胶囊，单击展开会话',
    movedLeft: '状态条已向左移动',
    movedRight: '状态条已向右移动',
    movedUp: '状态条已向上移动',
    movedDown: '状态条已向下移动',
    docked: {
      'top-center': '状态条已停靠到顶部居中',
      'top-right': '状态条已停靠到右上角',
      'top-left': '状态条已停靠到左上角',
      'bottom-center': '状态条已停靠到底部居中'
    }
  },
  fr: {
    locale: 'fr',
    langTag: 'fr',
    dir: 'ltr',
    running: 'En cours',
    thinking: 'Réflexion',
    working: 'En action',
    waitingApproval: 'Approbation',
    idleReady: 'Prêt',
    selectWindowTitle: 'Autoriser Anda à contrôler une fenêtre ?',
    selectMultiple: 'Sélection multiple',
    addWindow: 'Choisir une autre fenêtre',
    moreWindows: 'Autres fenêtres',
    scope: {
      observe_only: 'Lecture seule',
      background_edit: 'Contrôle en arrière-plan',
      interactive_input: 'Contrôle du clavier et de la souris'
    },
    modality: {
      ax_only: 'Accessibilité uniquement',
      ax_and_local_ocr: 'Accessibilité et OCR local',
      ax_ocr_and_vision: 'Accessibilité, OCR local et captures de fenêtre'
    },
    models: 'Modèles',
    connectingTo: (app) => `Connexion à ${app}`,
    operatingApp: (app) => `Action dans ${app}`,
    observingLabel: 'Observation...',
    observingApp: (app) => `Observation de ${app}`,
    executingStep: "Exécution de l'étape",
    confirmTitle: "Confirmer l'action",
    confirmExpired: 'Confirmation expirée',
    handoffTitle: 'À vous de jouer',
    handoffSubtitle: (app) => `Continuer dans ${app}`,
    taskEndedTitle: 'Tâche terminée',
    openAnda: 'Ouvrir Anda',
    stop: 'Arrêter la tâche',
    expand: 'Ouvrir la fenêtre Anda',
    deny: 'Refuser',
    denyAndStop: 'Refuser et arrêter',
    approveOnce: 'Autoriser une fois',
    approve: 'Autoriser',
    alwaysAllow: 'Toujours autoriser',
    allow: 'Autoriser',
    sessionsCount: (n) => (n === 1 ? '1 session' : `${n} sessions`),
    pendingCount: (n) => `${n} en attente`,
    answerInChat: 'Répondre dans le chat',
    noActiveSessions: 'Aucune session active',
    expandDrawer: 'Afficher les sessions actives',
    collapseDrawer: 'Réduire',
    pinDrawer: 'Garder ouvert',
    unpinDrawer: 'Détacher',
    snapToNotch: 'Ancrer en haut',
    detachToPill: 'Détacher en pilule flottante',
    snappedToNotch: 'Ancré en îlot supérieur',
    detachedToPill: 'Détaché en pilule flottante',
    refresh: 'Actualiser les sessions',
    settings: 'Paramètres',
    stopSession: 'Arrêter la session',
    openSession: 'Ouvrir la conversation',
    voiceStart: 'Entrée vocale',
    voiceStop: 'Terminer et envoyer',
    voiceCancel: 'Annuler la voix',
    voiceListening: 'Écoute',
    voiceProcessing: 'Transcription…',
    voiceSpeaking: 'Lecture vocale',
    voiceHandsFree: 'Mains libres',
    voiceConfigure: 'Configurer la voix',
    voiceUnavailable: 'La transcription vocale n’est pas configurée',
    voiceFailed: 'Échec de l’entrée vocale',
    voiceOffline: 'Anda n’est pas connecté',
    voiceShortcutTaken: (key) => `${key} est déjà utilisé par une autre application`,
    dragHandle:
      'Déplacer la barre Anda. Glissez en haut pour ancrer ou cliquez pour afficher les sessions.',
    movedLeft: "Barre d'état déplacée à gauche",
    movedRight: "Barre d'état déplacée à droite",
    movedUp: "Barre d'état déplacée vers le haut",
    movedDown: "Barre d'état déplacée vers le bas",
    docked: {
      'top-center': "Barre d'état ancrée en haut au centre",
      'top-right': "Barre d'état ancrée en haut à droite",
      'top-left': "Barre d'état ancrée en haut à gauche",
      'bottom-center': "Barre d'état ancrée en bas au centre"
    }
  },
  es: {
    locale: 'es',
    langTag: 'es',
    dir: 'ltr',
    running: 'En ejecución',
    thinking: 'Pensando',
    working: 'Trabajando',
    waitingApproval: 'Aprobación',
    idleReady: 'Listo',
    selectWindowTitle: '¿Permitir que Anda opere una ventana?',
    selectMultiple: 'Selección múltiple',
    addWindow: 'Elegir otra ventana',
    moreWindows: 'Más ventanas',
    scope: {
      observe_only: 'Solo lectura',
      background_edit: 'Control en segundo plano',
      interactive_input: 'Control del teclado y el ratón'
    },
    modality: {
      ax_only: 'Solo accesibilidad',
      ax_and_local_ocr: 'Accesibilidad y OCR local',
      ax_ocr_and_vision: 'Accesibilidad, OCR local y capturas de ventana'
    },
    models: 'Modelos',
    connectingTo: (app) => `Conectando con ${app}`,
    operatingApp: (app) => `Operando en ${app}`,
    observingLabel: 'Observando...',
    observingApp: (app) => `Observando ${app}`,
    executingStep: 'Ejecutando paso',
    confirmTitle: 'Confirmar acción',
    confirmExpired: 'Confirmación vencida',
    handoffTitle: 'Tu turno',
    handoffSubtitle: (app) => `Continúa en ${app}`,
    taskEndedTitle: 'Tarea finalizada',
    openAnda: 'Abrir Anda',
    stop: 'Detener tarea',
    expand: 'Abrir ventana de Anda',
    deny: 'Denegar',
    denyAndStop: 'Denegar y detener',
    approveOnce: 'Aprobar una vez',
    approve: 'Aprobar',
    alwaysAllow: 'Permitir siempre',
    allow: 'Permitir',
    sessionsCount: (n) => (n === 1 ? '1 sesión' : `${n} sesiones`),
    pendingCount: (n) => (n === 1 ? '1 pendiente' : `${n} pendientes`),
    answerInChat: 'Responder en el chat',
    noActiveSessions: 'Sin sesiones activas',
    expandDrawer: 'Mostrar sesiones activas',
    collapseDrawer: 'Contraer',
    pinDrawer: 'Fijar abierto',
    unpinDrawer: 'Desfijar',
    snapToNotch: 'Acoplar arriba como isla',
    detachToPill: 'Separar como cápsula flotante',
    snappedToNotch: 'Acoplado arriba como isla',
    detachedToPill: 'Separado como cápsula flotante',
    refresh: 'Actualizar sesiones',
    settings: 'Ajustes',
    stopSession: 'Detener sesión',
    openSession: 'Abrir conversación',
    voiceStart: 'Entrada de voz',
    voiceStop: 'Terminar y enviar',
    voiceCancel: 'Cancelar voz',
    voiceListening: 'Escuchando',
    voiceProcessing: 'Transcribiendo…',
    voiceSpeaking: 'Hablando',
    voiceHandsFree: 'Manos libres',
    voiceConfigure: 'Configurar voz',
    voiceUnavailable: 'La transcripción de voz no está configurada',
    voiceFailed: 'Error en la entrada de voz',
    voiceOffline: 'Anda no está conectado',
    voiceShortcutTaken: (key) => `Otra aplicación ya usa ${key}`,
    dragHandle:
      'Mover barra de Anda. Arrastra arriba para acoplar como isla o haz clic para ver sesiones.',
    movedLeft: 'Barra de estado movida a la izquierda',
    movedRight: 'Barra de estado movida a la derecha',
    movedUp: 'Barra de estado movida hacia arriba',
    movedDown: 'Barra de estado movida hacia abajo',
    docked: {
      'top-center': 'Barra de estado anclada arriba al centro',
      'top-right': 'Barra de estado anclada arriba a la derecha',
      'top-left': 'Barra de estado anclada arriba a la izquierda',
      'bottom-center': 'Barra de estado anclada abajo al centro'
    }
  },
  ru: {
    locale: 'ru',
    langTag: 'ru',
    dir: 'ltr',
    running: 'Выполняется',
    thinking: 'Думает',
    working: 'В работе',
    waitingApproval: 'Одобрение',
    idleReady: 'Готов',
    selectWindowTitle: 'Разрешить Anda управлять окном?',
    selectMultiple: 'Выбрать несколько',
    addWindow: 'Выбрать ещё одно окно',
    moreWindows: 'Другие окна',
    scope: {
      observe_only: 'Только просмотр',
      background_edit: 'Фоновое управление',
      interactive_input: 'Управление клавиатурой и мышью'
    },
    modality: {
      ax_only: 'Только универсальный доступ',
      ax_and_local_ocr: 'Универсальный доступ и локальное распознавание текста',
      ax_ocr_and_vision: 'Универсальный доступ, локальное распознавание текста и снимки окна'
    },
    models: 'Модели',
    connectingTo: (app) => `Подключение к ${app}`,
    operatingApp: (app) => `Работа в ${app}`,
    observingLabel: 'Наблюдение...',
    observingApp: (app) => `Наблюдение за ${app}`,
    executingStep: 'Выполнение шага',
    confirmTitle: 'Подтвердите действие',
    confirmExpired: 'Время подтверждения истекло',
    handoffTitle: 'Ваш ход',
    handoffSubtitle: (app) => `Продолжите в ${app}`,
    taskEndedTitle: 'Задача завершена',
    openAnda: 'Открыть Anda',
    stop: 'Остановить задачу',
    expand: 'Открыть окно Anda',
    deny: 'Отклонить',
    denyAndStop: 'Отклонить и остановить',
    approveOnce: 'Разрешить один раз',
    approve: 'Разрешить',
    alwaysAllow: 'Всегда разрешать',
    allow: 'Разрешить',
    sessionsCount: (n) => `${n} сесс.`,
    pendingCount: (n) => `${n} ждёт`,
    answerInChat: 'Ответить в чате',
    noActiveSessions: 'Нет активных сессий',
    expandDrawer: 'Показать активные сессии',
    collapseDrawer: 'Свернуть',
    pinDrawer: 'Закрепить',
    unpinDrawer: 'Открепить',
    snapToNotch: 'Прикрепить к верхнему краю',
    detachToPill: 'Открепить как плавающую капсулу',
    snappedToNotch: 'Закреплено у верхнего края',
    detachedToPill: 'Откреплено как капсула',
    refresh: 'Обновить сессии',
    settings: 'Настройки',
    stopSession: 'Остановить сессию',
    openSession: 'Открыть диалог',
    voiceStart: 'Голосовой ввод',
    voiceStop: 'Завершить и отправить',
    voiceCancel: 'Отменить голос',
    voiceListening: 'Слушаю',
    voiceProcessing: 'Распознавание…',
    voiceSpeaking: 'Озвучивание',
    voiceHandsFree: 'Без рук',
    voiceConfigure: 'Настроить голос',
    voiceUnavailable: 'Распознавание речи не настроено',
    voiceFailed: 'Сбой голосового ввода',
    voiceOffline: 'Нет подключения к Anda',
    voiceShortcutTaken: (key) => `${key} уже занято другим приложением`,
    dragHandle:
      'Переместить панель Anda. Потяните к верху для острова или нажмите для списка сессий.',
    movedLeft: 'Панель состояния сдвинута влево',
    movedRight: 'Панель состояния сдвинута вправо',
    movedUp: 'Панель состояния сдвинута вверх',
    movedDown: 'Панель состояния сдвинута вниз',
    docked: {
      'top-center': 'Панель состояния закреплена сверху по центру',
      'top-right': 'Панель состояния закреплена сверху справа',
      'top-left': 'Панель состояния закреплена сверху слева',
      'bottom-center': 'Панель состояния закреплена снизу по центру'
    }
  },
  ar: {
    locale: 'ar',
    langTag: 'ar',
    dir: 'rtl',
    running: 'جارٍ التنفيذ',
    thinking: 'يفكر',
    working: 'يعمل',
    waitingApproval: 'موافقة',
    idleReady: 'جاهز',
    selectWindowTitle: 'هل تسمح لـ Anda بالتحكم في نافذة؟',
    selectMultiple: 'تحديد متعدد',
    addWindow: 'اختيار نافذة أخرى',
    moreWindows: 'المزيد من النوافذ',
    scope: {
      observe_only: 'عرض فقط',
      background_edit: 'التحكّم في الخلفية',
      interactive_input: 'التحكّم بلوحة المفاتيح والمؤشر'
    },
    modality: {
      ax_only: 'تسهيلات الاستخدام فقط',
      ax_and_local_ocr: 'تسهيلات الاستخدام والتعرّف المحلي على النصوص',
      ax_ocr_and_vision: 'تسهيلات الاستخدام والتعرّف المحلي على النصوص وصور النافذة'
    },
    models: 'النماذج',
    connectingTo: (app) => `جارٍ الاتصال بـ ${app}`,
    operatingApp: (app) => `جارٍ العمل في ${app}`,
    observingLabel: 'جارٍ المراقبة...',
    observingApp: (app) => `جارٍ مراقبة ${app}`,
    executingStep: 'جارٍ تنفيذ الخطوة',
    confirmTitle: 'تأكيد الإجراء',
    confirmExpired: 'انتهت مهلة التأكيد',
    handoffTitle: 'دورك الآن',
    handoffSubtitle: (app) => `تابع في ${app}`,
    taskEndedTitle: 'انتهت المهمة',
    openAnda: 'فتح Anda',
    stop: 'إيقاف المهمة',
    expand: 'فتح نافذة Anda',
    deny: 'رفض',
    denyAndStop: 'رفض وإيقاف',
    approveOnce: 'موافقة مرة واحدة',
    approve: 'موافقة',
    alwaysAllow: 'السماح دائمًا',
    allow: 'سماح',
    sessionsCount: (n) => (n === 1 ? 'جلسة واحدة' : `${n} جلسات`),
    pendingCount: (n) => `${n} بانتظار الموافقة`,
    answerInChat: 'الرد في المحادثة',
    noActiveSessions: 'لا توجد جلسات نشطة',
    expandDrawer: 'عرض الجلسات النشطة',
    collapseDrawer: 'طي',
    pinDrawer: 'تثبيت مفتوحًا',
    unpinDrawer: 'إلغاء التثبيت',
    snapToNotch: 'تثبيت كجزيرة علوية',
    detachToPill: 'فصل ككبسولة عائمة',
    snappedToNotch: 'تم التثبيت كجزيرة علوية',
    detachedToPill: 'تم الفصل ككبسولة عائمة',
    refresh: 'تحديث الجلسات',
    settings: 'الإعدادات',
    stopSession: 'إيقاف الجلسة',
    openSession: 'فتح المحادثة',
    voiceStart: 'إدخال صوتي',
    voiceStop: 'إنهاء وإرسال',
    voiceCancel: 'إلغاء الصوت',
    voiceListening: 'جارٍ الاستماع',
    voiceProcessing: 'جارٍ النسخ…',
    voiceSpeaking: 'جارٍ التحدث',
    voiceHandsFree: 'تحدث حر',
    voiceConfigure: 'إعداد الصوت',
    voiceUnavailable: 'لم يتم إعداد تحويل الصوت إلى نص',
    voiceFailed: 'تعذّر الإدخال الصوتي',
    voiceOffline: 'Anda غير متصل',
    voiceShortcutTaken: (key) => `يستخدم تطبيق آخر ${key} بالفعل`,
    dragHandle:
      'تحريك شريط Anda. اسحب للحافة العلوية للتثبيت كجزيرة أو انقر لعرض الجلسات.',
    movedLeft: 'تم تحريك شريط الحالة لليسار',
    movedRight: 'تم تحريك شريط الحالة لليمين',
    movedUp: 'تم تحريك شريط الحالة للأعلى',
    movedDown: 'تم تحريك شريط الحالة للأسفل',
    docked: {
      'top-center': 'تم تثبيت شريط الحالة أعلى الوسط',
      'top-right': 'تم تثبيت شريط الحالة أعلى اليمين',
      'top-left': 'تم تثبيت شريط الحالة أعلى اليسار',
      'bottom-center': 'تم تثبيت شريط الحالة أسفل الوسط'
    }
  }
}

export function computerPillLocale(language: string | undefined): ComputerPillLocale {
  const base = (language || 'en').toLowerCase().split(/[-_]/)[0]
  if (base === 'zh' || base === 'fr' || base === 'es' || base === 'ru' || base === 'ar') {
    return base
  }
  return 'en'
}

export function computerPillCopy(language: string | undefined): ComputerPillCopy {
  return COPY[computerPillLocale(language)]
}
